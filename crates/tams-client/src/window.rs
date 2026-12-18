//! Window-based resolution for live (growing) flows and playlist pre-flight (M3, C2).
//!
//! # Contract types
//!
//! [`WindowRequest`], [`ResolvedWindow`] and [`Preflight`] are the `playout-core` types
//! (re-exported).
//!
//! # Semantics
//!
//! * Time is the flow timeline (TAI ns). Gateway 0.3.0 stores no `ts_offset` /
//!   `object_timerange`, so segments carry `ts_offset_ns == 0` and PTS equals the flow
//!   timeline; nothing here applies an offset.
//! * A request with `from_ns == to_ns == 0` and no `after_ns` is a head probe (live_edge items):
//!   no segments, `head_ns` only.
//! * `resolve_window` lists `[from_ns, to_ns)` with paging. Without `after_ns` it returns
//!   every segment overlapping the window. With `after_ns` (end of the newest segment the
//!   caller already has) it long-polls (`newer_than=<after_ns>&wait_ms`) and returns only
//!   segments with `end_ns > after_ns`; a store that ignores the extension (answers at
//!   once with nothing newer) is polled every [`ClientOptions::live_poll`] until `wait_ms`
//!   has elapsed.
//! * Gaps are reported, not hidden: `covered_to_ns` is the end of the contiguous chain
//!   starting at `after_ns` (or `from_ns`), clamped to `to_ns`; segments after a gap are
//!   still returned (their `start_ns > covered_to_ns`) so the caller can resync.
//! * An empty result is `Ok` with no segments (live flows start empty); the flow not
//!   existing is [`TamsError::Gone`]; a segment without `get_urls` (retention removed the
//!   object) is [`TamsError::Gone`]. A truncated listing stays [`TamsError::Truncated`].

use crate::client::TamsClient;
use crate::error::TamsError;
use crate::model::SegmentQuery;
use crate::secret::{redact_url, same_origin};
use crate::timerange::TimeRange;
use playout_core::{FlowFormat, MediaSegment, TamsRef};
pub use playout_core::{Preflight, ResolvedWindow, WindowRequest};
use reqwest::Url;
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, warn};
use uuid::Uuid;

impl TamsClient {
    fn check_store(&self, r: &TamsRef, what: &str) -> Result<(), TamsError> {
        let store = Url::parse(r.store.trim())
            .map_err(|_| TamsError::Invalid(format!("{what}: bad store URL")))?;
        if !same_origin(&store, self.base_url()) {
            return Err(TamsError::Invalid(format!(
                "{what}: store {} is not the configured gateway origin; credentials are only sent to the gateway origin",
                redact_url(store.as_str())
            )));
        }
        if !r.audio_flows.is_empty() {
            return Err(TamsError::FormatUnknown(format!(
                "{what}: unsupported: separate audio_flows are not supported yet; reference a muxed multi flow"
            )));
        }
        Ok(())
    }

    /// End of the newest segment of the flow (the live head), or `None` for an empty flow.
    /// Asks the store for the newest segment (`reverse_order=true&limit=1`); needs a store
    /// that honours `reverse_order` (the segments of that one page are max-reduced, so a
    /// store that ignores it yields an underestimate rather than garbage).
    pub async fn head_ns(&self, flow_id: Uuid) -> Result<Option<i64>, TamsError> {
        let q = SegmentQuery::new().reverse_order(true).limit(1);
        let page = self.list_segments_page(flow_id, &q, None).await?;
        Ok(page.segments.iter().map(|s| s.end_ns).max())
    }

    /// Default live start: `head - live_delay` (flow timeline ns); `None` if the flow has no
    /// segments yet. Clamped to be non-negative.
    pub async fn live_start_ns(
        &self,
        flow_id: Uuid,
        live_delay: Duration,
    ) -> Result<Option<i64>, TamsError> {
        let delay = i64::try_from(live_delay.as_nanos()).unwrap_or(i64::MAX);
        Ok(self
            .head_ns(flow_id)
            .await?
            .map(|h| h.saturating_sub(delay).max(0)))
    }

    /// Segments of `r`'s flow for the window `req` (see the module docs for semantics).
    pub async fn resolve_window(
        &self,
        r: &TamsRef,
        req: &WindowRequest,
    ) -> Result<ResolvedWindow, TamsError> {
        let what = format!("item {}", req.item_id);
        self.check_store(r, &what)?;
        if req.from_ns == 0 && req.to_ns == 0 && req.after_ns.is_none() {
            // Head probe (live_edge items): no segments, just the flow's head.
            let flow = self.get_flow(r.flow_id).await?;
            let format = self.flow_format(&flow).await?;
            let head_ns = self.head_ns(r.flow_id).await?;
            return Ok(ResolvedWindow {
                format,
                segments: Vec::new(),
                covered_to_ns: 0,
                head_ns,
                ended: flow.timerange.is_some_and(|t| t.end().is_some()),
            });
        }
        if req.to_ns <= req.from_ns {
            return Err(TamsError::Invalid(format!(
                "{what}: empty window [{}_{})",
                req.from_ns, req.to_ns
            )));
        }
        let live = r.is_live() || req.after_ns.is_some();
        let flow = self.get_flow(r.flow_id).await?;
        let format = self.flow_format(&flow).await?;
        let ended = flow.timerange.is_some_and(|t| t.end().is_some());

        let q = SegmentQuery::new().timerange(TimeRange::from_ns(req.from_ns, req.to_ns));
        let tol = i64::try_from(self.options().coverage_tolerance.as_nanos()).unwrap_or(i64::MAX);

        let mut segs = match req.after_ns {
            None => self.list_segments(r.flow_id, &q).await?,
            Some(after) => {
                self.poll_newer(r.flow_id, q, after, req.wait_ms, ended)
                    .await?
            }
        };
        segs.retain(|s| s.start_ns < req.to_ns && s.end_ns > req.from_ns);
        segs.sort_by_key(|s| (s.start_ns, s.end_ns));
        let mut seen = HashSet::new();
        segs.retain(|s| seen.insert((s.object_id.clone(), s.start_ns, s.end_ns)));
        if let Some(s) = segs.iter().find(|s| s.urls.is_empty()) {
            return Err(TamsError::gone(format!(
                "segment {} has no get_urls (removed by retention?)",
                s.object_id
            )));
        }

        let start = req.after_ns.map_or(req.from_ns, |a| a.max(req.from_ns));
        let mut covered = start;
        for s in &segs {
            if s.start_ns <= covered.saturating_add(tol) {
                covered = covered.max(s.end_ns);
            } else {
                warn!(
                    "TAMS: gap in flow {} between {}ns and {}ns (item {})",
                    r.flow_id, covered, s.start_ns, req.item_id
                );
                break;
            }
        }
        let covered_to_ns = covered.min(req.to_ns);

        let head_ns = if live {
            let window_head = segs.iter().map(|s| s.end_ns).max();
            match self.head_ns(r.flow_id).await {
                Ok(h) => h.max(window_head),
                Err(e) if e.is_gone() => return Err(e),
                Err(e) => {
                    debug!("TAMS: head of flow {} unknown: {e}", r.flow_id);
                    window_head
                }
            }
        } else {
            None
        };
        debug!(
            "TAMS: window of item {}: {} segments, covered to {}ns, head {:?}, ended {}",
            req.item_id,
            segs.len(),
            covered_to_ns,
            head_ns,
            ended
        );
        Ok(ResolvedWindow {
            format,
            segments: segs,
            covered_to_ns,
            head_ns,
            ended,
        })
    }

    /// Long-poll for segments with `end_ns > after`; polling fallback for stores that answer
    /// at once. Returns as soon as something newer exists, the flow has ended, or `wait_ms`
    /// is used up (then possibly empty).
    async fn poll_newer(
        &self,
        flow_id: Uuid,
        q: SegmentQuery,
        after: i64,
        wait_ms: u64,
        ended: bool,
    ) -> Result<Vec<MediaSegment>, TamsError> {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let poll = self.options().live_poll;
        let mut hold_ms = wait_ms;
        loop {
            let q = q.clone().long_poll(after, hold_ms);
            let mut segs = self.list_segments(flow_id, &q).await?;
            segs.retain(|s| s.end_ns > after);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !segs.is_empty() || ended || remaining.is_zero() {
                return Ok(segs);
            }
            // Nothing newer and time left: the store did not hold the request (or released
            // it early). Poll.
            tokio::time::sleep(poll.min(remaining)).await;
            hold_ms = u64::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis(),
            )
            .unwrap_or(u64::MAX);
        }
    }

    /// Pre-flight check of an item against the store (ADR 0001 §14).
    ///
    /// * flow 404 -> [`TamsError::Gone`]; bounded range with no segments -> `Gone`;
    ///   `audio_flows` set -> [`TamsError::FormatUnknown`] ("unsupported: ...");
    ///   flow without a usable format -> `FormatUnknown`; network/token/5xx -> `Unavailable`
    ///   (unknown: the caller applies the edit anyway).
    /// * `covers_timerange`: bounded range - the segments cover it without gaps; live
    ///   (open end) - the flow has a head (at least one segment). A live flow that is still
    ///   empty is `Ok` with `covers_timerange: false`, `segments_found: 0` (not `Gone`:
    ///   ingest may simply not have started).
    /// * `format_ok`: width, height, frame rate, audio rate and channels equal `program`
    ///   where both sides know them.
    pub async fn preflight(
        &self,
        r: &TamsRef,
        program: &FlowFormat,
    ) -> Result<Preflight, TamsError> {
        let what = format!("flow {}", r.flow_id);
        self.check_store(r, &what)?;
        let range: TimeRange = r.timerange.parse()?;
        let flow = self.get_flow(r.flow_id).await?;
        let format = self.flow_format(&flow).await?;
        let format_ok = match format_diff(&format, program) {
            None => true,
            Some(d) => {
                warn!("TAMS: {what} does not match the program format: {d}");
                false
            }
        };

        if range.is_empty() {
            return Err(TamsError::Invalid(format!("{what}: empty timerange")));
        }
        if let (false, Some((from, to))) = (r.is_live(), range.bounds()) {
            let q = SegmentQuery::new().timerange(range);
            let mut segs = self.list_segments(r.flow_id, &q).await?;
            segs.retain(|s| s.start_ns < to && s.end_ns > from);
            if segs.is_empty() {
                return Err(TamsError::gone(format!(
                    "flow {} has no segments in {range}",
                    r.flow_id
                )));
            }
            segs.sort_by_key(|s| (s.start_ns, s.end_ns));
            let tol =
                i64::try_from(self.options().coverage_tolerance.as_nanos()).unwrap_or(i64::MAX);
            let mut covered = from;
            for s in &segs {
                if s.start_ns > covered.saturating_add(tol) {
                    break;
                }
                covered = covered.max(s.end_ns);
            }
            return Ok(Preflight {
                covers_timerange: covered >= to.saturating_sub(tol),
                format_ok,
                segments_found: segs.len(),
            });
        }
        // Live: has a head.
        let head = self.head_ns(r.flow_id).await?;
        Ok(Preflight {
            covers_timerange: head.is_some(),
            format_ok,
            segments_found: usize::from(head.is_some()),
        })
    }
}

/// First difference between a flow's format and the program format (known fields only).
fn format_diff(flow: &FlowFormat, program: &FlowFormat) -> Option<String> {
    if let (Some(fw), Some(fh), Some(pw), Some(ph)) =
        (flow.width, flow.height, program.width, program.height)
    {
        if (fw, fh) != (pw, ph) {
            return Some(format!("video is {fw}x{fh}, program is {pw}x{ph}"));
        }
    }
    if let (Some((fn_, fd)), Some((pn, pd))) = (flow.frame_rate, program.frame_rate) {
        if u64::from(fn_) * u64::from(pd) != u64::from(pn) * u64::from(fd) {
            return Some(format!("frame rate is {fn_}/{fd}, program is {pn}/{pd}"));
        }
    }
    if let (Some(f), Some(p)) = (flow.audio_sample_rate, program.audio_sample_rate) {
        if f != p {
            return Some(format!("audio is {f} Hz, program is {p} Hz"));
        }
    }
    if let (Some(f), Some(p)) = (flow.audio_channels, program.audio_channels) {
        if f != p {
            return Some(format!("audio is {f}ch, program is {p}ch"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_diff_table() {
        let f = |w, h, fr, ar, ch| FlowFormat {
            width: Some(w),
            height: Some(h),
            frame_rate: Some(fr),
            audio_sample_rate: Some(ar),
            audio_channels: Some(ch),
            ..Default::default()
        };
        let p = f(1280, 720, (25, 1), 48000, 2);
        assert!(format_diff(&p, &p).is_none());
        assert!(format_diff(&f(1280, 720, (50, 2), 48000, 2), &p).is_none());
        assert!(format_diff(&f(1920, 1080, (25, 1), 48000, 2), &p).is_some());
        assert!(format_diff(&f(1280, 720, (30, 1), 48000, 2), &p).is_some());
        assert!(format_diff(&f(1280, 720, (25, 1), 44100, 2), &p).is_some());
        assert!(format_diff(&f(1280, 720, (25, 1), 48000, 6), &p).is_some());
        // Unknown fields are skipped.
        assert!(format_diff(&FlowFormat::default(), &p).is_none());
    }
}
