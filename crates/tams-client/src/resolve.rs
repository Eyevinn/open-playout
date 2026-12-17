//! `resolve(&PlaylistItem) -> ResolvedClip`: pre-flight and resolution of a playlist
//! item against a TAMS store (ADR 0001 §4, §11, §14).

use crate::client::TamsClient;
use crate::error::{TamsError, UnavailableKind};
use crate::model::{Flow, FlowKind, SegmentQuery};
use crate::secret::same_origin;
use crate::timerange::TimeRange;
use playout_core::{FlowFormat, PlaylistItem, ResolvedClip};
use reqwest::Url;
use tracing::{debug, warn};
use uuid::Uuid;

impl TamsClient {
    /// Resolve a playlist item to ordered, presigned-URL segments covering its timerange,
    /// plus the flow's format.
    ///
    /// The item's `tams.store` must have the same origin as this client's gateway (the
    /// client holds the credentials for exactly that origin); a different origin is
    /// [`TamsError::Invalid`]. Segments are sorted, deduplicated against the requested
    /// range, and checked for gaps; the first/last segment may extend beyond
    /// `[in_ns, out_ns)` - the clip's `in_ns`/`out_ns` and each segment's
    /// `start_ns`/`end_ns`/`ts_offset_ns`/`object_range_ns` give the exact trim.
    ///
    /// Errors: [`TamsError::Gone`] (404 flow, no segments, segment without URLs),
    /// [`TamsError::NotCovered`] (gap), [`TamsError::Unavailable`]/[`TamsError::Truncated`]
    /// (unknown state, retry), [`TamsError::FormatUnknown`] (flow exists, format unusable).
    pub async fn resolve(&self, item: &PlaylistItem) -> Result<ResolvedClip, TamsError> {
        let r = &item.tams;
        let store = Url::parse(r.store.trim())
            .map_err(|_| TamsError::Invalid(format!("item {}: bad store URL", item.id)))?;
        if !same_origin(&store, self.base_url()) {
            return Err(TamsError::Invalid(format!(
                "item {}: store {} is not the configured gateway origin; credentials are only sent to the gateway origin",
                item.id,
                crate::secret::redact_url(store.as_str())
            )));
        }
        if !r.audio_flows.is_empty() {
            return Err(TamsError::FormatUnknown(format!(
                "item {}: separate audio_flows are not supported yet; reference a muxed multi flow",
                item.id
            )));
        }
        let range: TimeRange = r.timerange.parse()?;
        let Some((in_ns, out_ns)) = range.bounds() else {
            return Err(TamsError::Invalid(format!(
                "item {}: timerange {:?} must be bounded and non-empty",
                item.id, r.timerange
            )));
        };

        let flow = self.get_flow(r.flow_id).await?;
        let format = self.flow_format(&flow).await?;

        let q = SegmentQuery::new().timerange(range);
        let mut segs = self.list_segments(r.flow_id, &q).await?;
        // The store lists overlapping segments; be defensive about extras.
        segs.retain(|s| s.start_ns < out_ns && s.end_ns > in_ns);
        if segs.is_empty() {
            return Err(TamsError::gone(format!(
                "flow {} has no segments in {}",
                r.flow_id, range
            )));
        }
        segs.sort_by_key(|s| (s.start_ns, s.end_ns));
        if let Some(s) = segs.iter().find(|s| s.urls.is_empty()) {
            return Err(TamsError::gone(format!(
                "segment {} has no get_urls",
                s.object_id
            )));
        }

        let tol = i64::try_from(self.options().coverage_tolerance.as_nanos()).unwrap_or(i64::MAX);
        check_coverage(&segs, in_ns, out_ns, tol)?;
        debug!(
            "TAMS: resolved item {} to {} segments of flow {}",
            item.id,
            segs.len(),
            r.flow_id
        );
        Ok(ResolvedClip {
            item_id: item.id.clone(),
            format,
            segments: segs,
            in_ns,
            out_ns,
        })
    }

    /// The program-format-relevant properties of a flow. For a multi flow the member flows
    /// (`flow_collection`) are read for video parameters and audio channels
    /// (`container_mapping.audio_track`).
    ///
    /// `video_codec` and `container` are the TAMS strings as stored (e.g. `video/h264`, `video/mp2t`).
    ///
    /// Errors with [`TamsError::FormatUnknown`] when there is no video, width/height/frame rate
    /// are missing, or the container is not MPEG-TS (the only supported container).
    pub async fn flow_format(&self, flow: &Flow) -> Result<FlowFormat, TamsError> {
        let mut video = None::<Flow>;
        let mut audio_channels = None;
        let mut audio_rate = None;
        let mut container = flow.container.clone();
        let mut codec = flow.codec.clone();
        let mut essence = flow.essence.clone();

        match flow.kind {
            FlowKind::Video => {}
            FlowKind::Multi => {
                for m in &flow.collection {
                    let member = match m.id.parse::<Uuid>() {
                        Ok(id) => match self.get_flow(id).await {
                            Ok(f) => Some(f),
                            Err(TamsError::Gone { .. }) => {
                                warn!(
                                    "TAMS: member flow {} of multi flow {} not found",
                                    m.id, flow.id
                                );
                                None
                            }
                            Err(e) => return Err(e),
                        },
                        Err(_) => None,
                    };
                    let kind = member.as_ref().map(|f| f.kind.clone());
                    let is_audio = m.is_audio_track
                        || kind == Some(FlowKind::Audio)
                        || m.role
                            .as_deref()
                            .is_some_and(|r| r.eq_ignore_ascii_case("audio"));
                    let is_video = kind == Some(FlowKind::Video)
                        || (kind.is_none()
                            && m.role
                                .as_deref()
                                .is_some_and(|r| r.eq_ignore_ascii_case("video")));
                    if is_video && video.is_none() {
                        video = member;
                    } else if is_audio && audio_channels.is_none() && audio_rate.is_none() {
                        audio_channels = m
                            .audio_track_channels
                            .or_else(|| member.as_ref().and_then(|f| f.essence.channels));
                        audio_rate = member.as_ref().and_then(|f| f.essence.sample_rate);
                    }
                }
                if let Some(v) = &video {
                    // The parent's own parameters win; members fill the gaps.
                    let e = &v.essence;
                    essence.frame_rate = essence.frame_rate.or(e.frame_rate);
                    essence.width = essence.width.or(e.width);
                    essence.height = essence.height.or(e.height);
                    codec = codec.or_else(|| v.codec.clone());
                    container = container.or_else(|| v.container.clone());
                }
            }
            ref other => {
                return Err(TamsError::FormatUnknown(format!(
                    "flow {} is {:?}, not a video or multi flow",
                    flow.id, other
                )))
            }
        }
        if flow.kind == FlowKind::Video {
            audio_channels = flow.essence.channels;
            audio_rate = flow.essence.sample_rate;
        }

        if let Some(c) = &container {
            if !c.to_ascii_lowercase().contains("mp2t") {
                return Err(TamsError::FormatUnknown(format!(
                    "flow {} container {c:?} is not MPEG-TS",
                    flow.id
                )));
            }
        }
        let missing: Vec<&str> = [
            ("frame_rate", essence.frame_rate.is_none()),
            ("frame_width", essence.width.is_none()),
            ("frame_height", essence.height.is_none()),
        ]
        .into_iter()
        .filter_map(|(n, m)| m.then_some(n))
        .collect();
        if !missing.is_empty() {
            return Err(TamsError::FormatUnknown(format!(
                "flow {} lacks essence_parameters: {}",
                flow.id,
                missing.join(", ")
            )));
        }
        Ok(FlowFormat {
            width: essence.width,
            height: essence.height,
            frame_rate: essence.frame_rate,
            video_codec: codec,
            container,
            audio_channels,
            audio_sample_rate: audio_rate,
        })
    }
}

/// Sorted segments must cover `[in_ns, out_ns)` without gaps larger than `tol` ns and
/// without overlaps larger than `tol` ns.
fn check_coverage(
    segs: &[playout_core::MediaSegment],
    in_ns: i64,
    out_ns: i64,
    tol: i64,
) -> Result<(), TamsError> {
    let first = &segs[0];
    if first.start_ns > in_ns.saturating_add(tol) {
        return Err(TamsError::NotCovered {
            from_ns: in_ns,
            to_ns: first.start_ns,
        });
    }
    let mut covered_to = first.end_ns;
    for s in &segs[1..] {
        if s.start_ns > covered_to.saturating_add(tol) {
            return Err(TamsError::NotCovered {
                from_ns: covered_to,
                to_ns: s.start_ns,
            });
        }
        if s.start_ns < covered_to.saturating_sub(tol) {
            return Err(TamsError::unavailable(
                UnavailableKind::Protocol,
                format!(
                    "overlapping segments around {}ns (object {})",
                    s.start_ns, s.object_id
                ),
            ));
        }
        covered_to = covered_to.max(s.end_ns);
    }
    if covered_to < out_ns.saturating_sub(tol) {
        return Err(TamsError::NotCovered {
            from_ns: covered_to,
            to_ns: out_ns,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use playout_core::MediaSegment;

    fn seg(s: i64, e: i64) -> MediaSegment {
        MediaSegment {
            object_id: format!("o{s}"),
            urls: vec!["http://x/y".into()],
            start_ns: s,
            end_ns: e,
            ts_offset_ns: 0,
            object_range_ns: None,
        }
    }

    #[test]
    fn coverage_table() {
        let ok = |v: &[(i64, i64)], i, o, tol| {
            let segs: Vec<_> = v.iter().map(|&(s, e)| seg(s, e)).collect();
            check_coverage(&segs, i, o, tol)
        };
        assert!(ok(&[(0, 10), (10, 20)], 0, 20, 0).is_ok());
        assert!(ok(&[(0, 10), (10, 20)], 3, 15, 0).is_ok());
        assert!(ok(&[(0, 10), (10, 20)], -0, 20, 0).is_ok());
        // gap in the middle
        assert!(matches!(
            ok(&[(0, 10), (11, 20)], 0, 20, 0),
            Err(TamsError::NotCovered {
                from_ns: 10,
                to_ns: 11
            })
        ));
        // within tolerance
        assert!(ok(&[(0, 10), (11, 20)], 0, 20, 1).is_ok());
        // head and tail
        assert!(matches!(
            ok(&[(5, 10)], 0, 10, 0),
            Err(TamsError::NotCovered {
                from_ns: 0,
                to_ns: 5
            })
        ));
        assert!(matches!(
            ok(&[(0, 10)], 0, 12, 0),
            Err(TamsError::NotCovered {
                from_ns: 10,
                to_ns: 12
            })
        ));
        // overlap
        assert!(matches!(
            ok(&[(0, 10), (5, 20)], 0, 20, 0),
            Err(TamsError::Unavailable {
                kind: UnavailableKind::Protocol,
                ..
            })
        ));
        assert!(ok(&[(0, 10), (9, 20)], 0, 20, 1).is_ok());
    }
}
