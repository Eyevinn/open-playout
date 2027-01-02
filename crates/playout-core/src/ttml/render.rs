//! Re-timing onto the program timeline, clipping, and splitting into short self-contained
//! documents (EN 303 560 §5.2.3.3, §5.2.3.5), with a hard work budget per segment.
//!
//! # Work budget
//!
//! A segment's content is cut at every change point (a begin or end of a timed element inside
//! the item window) and each elementary interval becomes one document holding exactly what is
//! active over it. The total cost is therefore roughly *(size of the active content) x
//! (number of intervals)*, which a hostile or pathological segment can make huge while staying
//! inside every input limit. So every operation done per interval is metered against
//! [`MAX_SEGMENT_WORK`] units for the segment:
//!
//! * one unit per byte appended to a document under construction (start and end tags with
//!   their attributes, text, the pruned head, the root and XML declaration), and per byte
//!   compared when merging equal neighbours or reusing a cached head;
//! * [`WORK_PER_NODE`] units per node visited (elements, text runs, children joining the active
//!   set, head definitions kept) and one per style reference followed.
//!
//! Everything that does not depend on the interval is done once per document at parse time
//! (see `document.rs`): blankness and whitespace collapsing, dropping subtrees that can never
//! show text, serialising start tags, resolving style/region references to indices. Setting
//! up a segment (intervals, change points, per-element sweeps) is linear in its nodes and is
//! metered too. Per interval, an element only visits its *active* children (a sweep over the
//! children sorted by begin), the head is pruned by walking only what is kept (and reused
//! when the set of references is unchanged), and a document over the one-PES limit aborts
//! as soon as it gets there.
//!
//! When a segment exceeds the budget or produces a document over one PES, it is reported once
//! in [`ItemSubtitles::errors`] and the rest of its stretch gets empty documents. Segments are
//! processed one at a time in timeline order (their windows are disjoint), so there is no
//! per-interval search over segments and only one segment's working state is alive at once.

use std::sync::Arc;

use super::document::{BodyNode, Head, Kind, TtmlDocument};
use super::pes::{pes_data_field, PesError, MAX_TTML_DOCUMENT_BYTES};
use super::xml::MAX_INPUT_BYTES;
use super::{TtmlError, EMPTY_DOCUMENT, MAX_DOCUMENT_DURATION_MS};

/// Work units one segment may spend on rendering (see the module documentation). A realistic
/// hour of subtitles in one segment needs well under a quarter of this.
pub const MAX_SEGMENT_WORK: u64 = 64 * 1024 * 1024;
/// Work units per node visited.
pub const WORK_PER_NODE: u64 = 32;
/// Longest item [`item_documents`] accepts (7 days), so the number of documents stays bounded.
pub const MAX_ITEM_DURATION_NS: i64 = 7 * 24 * 3600 * 1_000_000_000;

const NS_PER_MS: i128 = 1_000_000;
/// Longest ` begin="<clock>" end="<clock>"` (13-digit hours for the largest i64 ms).
const TIMING_SLOT_MAX: usize = 64;
const XML_DECL: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>";

/// One TTML object of a subtitle flow with its TAMS timing (mirror of
/// `tams_client::TtmlSegment`, borrowed so `playout-core` does not depend on `tams-client`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtmlInput<'a> {
    /// Segment timerange start in the flow (TAI ns, inclusive).
    pub start_ns: i64,
    /// Segment timerange end in the flow (TAI ns, exclusive).
    pub end_ns: i64,
    /// TAMS `ts_offset`: `object time + ts_offset = flow time`.
    pub ts_offset_ns: i64,
    /// TAMS `object_timerange` (object time), if the store reported it.
    pub object_range_ns: Option<(i64, i64)>,
    /// The TTML document bytes (must be UTF-8).
    pub data: &'a [u8],
}

/// Where an item sits: its in/out on the flow timeline and its start on the program timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemPlacement {
    /// Item in point on the flow timeline (TAI ns, inclusive).
    pub in_ns: i64,
    /// Item out point on the flow timeline (TAI ns, exclusive).
    pub out_ns: i64,
    /// Program timeline time at which `in_ns` plays (ns, >= 0).
    pub program_start_ns: i64,
}

/// The parts of a non-empty document around the body timing slot.
#[derive(Debug, PartialEq, Eq)]
struct Template {
    /// XML declaration, root start tag, pruned head, body start tag (without `>`).
    pre: String,
    /// `>`, body content, body and root end tags.
    post: String,
}

/// One self-contained TTML document for the packetiser.
///
/// Times are on the program timeline, whole milliseconds. A non-empty document carries
/// `begin`/`end` on `body` in clock time (`hh:mm:ss.mmm`) on the same timeline, so the pipeline
/// uses `begin_ns` as the PES PTS and `segment_mediatime = begin_ns / 100 us`
/// ([`segment_mediatime`](Self::segment_mediatime)): the same instant.
///
/// Consecutive documents with the same content share it, so a long run costs one copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleDocument {
    /// Start on the program timeline (ns, a multiple of 1 ms).
    pub begin_ns: i64,
    /// End on the program timeline (ns, a multiple of 1 ms); at most 5 s after `begin_ns`.
    pub end_ns: i64,
    content: Option<Arc<Template>>,
}

impl SubtitleDocument {
    fn new(a_ms: i64, b_ms: i64, content: Option<Arc<Template>>) -> Self {
        // Callers keep `b_ms * 1e6` within i64; saturate rather than wrap regardless.
        SubtitleDocument {
            begin_ns: a_ms.saturating_mul(1_000_000),
            end_ns: b_ms.saturating_mul(1_000_000),
            content,
        }
    }

    /// True for the empty document ([`EMPTY_DOCUMENT`], EN 303 560 §5.2.3.5).
    pub fn is_empty(&self) -> bool {
        self.content.is_none()
    }

    /// The document bytes (UTF-8), at most [`MAX_TTML_DOCUMENT_BYTES`].
    pub fn xml(&self) -> String {
        match &self.content {
            None => EMPTY_DOCUMENT.to_string(),
            Some(t) => {
                let mut s = String::with_capacity(t.pre.len() + t.post.len() + TIMING_SLOT_MAX);
                s.push_str(&t.pre);
                s.push_str(" begin=\"");
                s.push_str(&clock_time(self.begin_ns / 1_000_000));
                s.push_str("\" end=\"");
                s.push_str(&clock_time(self.end_ns / 1_000_000));
                s.push('"');
                s.push_str(&t.post);
                s
            }
        }
    }

    /// `segment_mediatime` (EN 303 560 table 16) in 100 us units: `begin_ns / 100_000`.
    pub fn segment_mediatime(&self) -> u64 {
        u64::try_from(self.begin_ns / 100_000).unwrap_or(0)
    }

    /// The EN 303 560 `PES_data_field` for this document.
    pub fn pes_data_field(&self) -> Result<Vec<u8>, PesError> {
        pes_data_field(self.segment_mediatime(), self.xml().as_bytes())
    }
}

/// A segment that could not be used (or only partly); its stretch, or the rest of it, was
/// filled with empty documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentError {
    /// Index of the segment in the input slice.
    pub index: usize,
    /// Why.
    pub error: TtmlError,
}

/// Result of [`item_documents`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSubtitles {
    /// Contiguous documents covering the whole item, each at most 5 s long.
    pub documents: Vec<SubtitleDocument>,
    /// Segments skipped or cut short (malformed, unsupported, oversized, over budget), in
    /// input order; the caller logs them.
    pub errors: Vec<SegmentError>,
}

/// `ns / 1 ms` rounded half up, if it fits `i64`.
fn round_ms(ns: i128) -> Option<i64> {
    let q = ns.div_euclid(NS_PER_MS);
    let r = ns.rem_euclid(NS_PER_MS);
    let q = if r >= NS_PER_MS / 2 {
        q.checked_add(1)?
    } else {
        q
    };
    i64::try_from(q).ok()
}

/// `hh:mm:ss.mmm` (hours at least two digits); negative input is clamped to 0.
pub fn clock_time(ms: i64) -> String {
    let ms = ms.max(0);
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Largest ms value whose ns fits `i64`.
const MAX_MS: i64 = i64::MAX / 1_000_000;

/// Empty documents (EN 303 560 §5.2.3.5) covering `[from_ns, to_ns)` on the program timeline,
/// at most 5 s each, e.g. for black/silence between items. Bounds are rounded to whole ms and
/// clamped to `[0, i64::MAX ns]`. Lazy, so a long stretch costs no memory.
pub fn empty_documents(from_ns: i64, to_ns: i64) -> EmptyDocuments {
    let a = round_ms(i128::from(from_ns.max(0)))
        .unwrap_or(MAX_MS)
        .min(MAX_MS);
    let b = round_ms(i128::from(to_ns.max(0)))
        .unwrap_or(MAX_MS)
        .min(MAX_MS);
    EmptyDocuments { next: a, end: b }
}

/// Iterator returned by [`empty_documents`].
#[derive(Debug, Clone)]
pub struct EmptyDocuments {
    next: i64,
    end: i64,
}

impl Iterator for EmptyDocuments {
    type Item = SubtitleDocument;

    fn next(&mut self) -> Option<SubtitleDocument> {
        if self.next >= self.end {
            return None;
        }
        let a = self.next;
        let b = self.end.min(a.saturating_add(MAX_DOCUMENT_DURATION_MS));
        self.next = b;
        Some(SubtitleDocument::new(a, b, None))
    }
}

/// Collects intervals into runs of equal content and splits runs into <= 5 s documents.
struct Emitter {
    docs: Vec<SubtitleDocument>,
    run: Option<(i64, i64, Option<Arc<Template>>)>,
}

impl Emitter {
    /// Bytes compared if `content` is checked against the current run.
    fn compare_cost(&self, content: &Option<Arc<Template>>) -> u64 {
        match (&self.run, content) {
            (Some((_, _, Some(_))), Some(t)) => (t.pre.len() + t.post.len()) as u64,
            _ => 1,
        }
    }

    fn push(&mut self, a: i64, b: i64, content: Option<Arc<Template>>) {
        if a >= b {
            return;
        }
        if let Some(run) = &mut self.run {
            if run.1 == a && run.2 == content {
                run.1 = b;
                return;
            }
        }
        self.flush();
        self.run = Some((a, b, content));
    }

    fn flush(&mut self) {
        if let Some((a, b, content)) = self.run.take() {
            let mut x = a;
            while x < b {
                let y = b.min(x.saturating_add(MAX_DOCUMENT_DURATION_MS));
                self.docs.push(SubtitleDocument::new(x, y, content.clone()));
                x = y;
            }
        }
    }
}

/// Why rendering a segment stopped.
enum Abort {
    TooLarge(usize),
    Budget,
}

impl Abort {
    fn into_error(self) -> TtmlError {
        match self {
            Abort::TooLarge(bytes) => TtmlError::DocumentTooLarge {
                bytes,
                max: MAX_TTML_DOCUMENT_BYTES,
            },
            Abort::Budget => TtmlError::WorkBudget {
                limit: MAX_SEGMENT_WORK,
            },
        }
    }
}

struct Meter {
    used: u64,
}

impl Meter {
    fn charge(&mut self, units: u64) -> Result<(), Abort> {
        self.used = self.used.saturating_add(units);
        if self.used > MAX_SEGMENT_WORK {
            Err(Abort::Budget)
        } else {
            Ok(())
        }
    }

    fn bytes(&mut self, n: usize) -> Result<(), Abort> {
        self.charge(n as u64)
    }

    fn nodes(&mut self, n: usize) -> Result<(), Abort> {
        self.charge((n as u64).saturating_mul(WORK_PER_NODE))
    }
}

/// Append `s` unless `out` would exceed `limit` bytes.
fn push_capped(out: &mut String, s: &str, limit: usize) -> Result<(), Abort> {
    let n = out.len().saturating_add(s.len());
    if n > limit {
        return Err(Abort::TooLarge(n));
    }
    out.push_str(s);
    Ok(())
}

/// Active children of one element, swept forward as the interval start increases.
#[derive(Default)]
struct Sweep {
    /// `(begin ms, position in kids)` of children ever active, sorted.
    by_begin: Vec<(i64, u32)>,
    /// Next entry of `by_begin` not yet joined.
    next: usize,
    /// `(position in kids, end ms)` of joined children, sorted by position.
    alive: Vec<(u32, i64)>,
}

/// One segment's working state.
struct Source<'d> {
    doc: &'d TtmlDocument,
    /// Program interval (ms) of every body node; `b >= e` = never active in the window.
    iv: Vec<(i64, i64)>,
    sweeps: Vec<Sweep>,
    points: Vec<i64>,
    meter: Meter,
    styles: Vec<u32>,
    regions: Vec<u32>,
    /// Last head: `(style refs, region refs, serialised head)`.
    head_cache: Option<(Vec<u32>, Vec<u32>, Arc<str>)>,
    mark: Vec<u32>,
    generation: u32,
}

impl<'d> Source<'d> {
    /// Set up the segment: intervals on the program timeline (ms), sweeps and change points.
    /// `w0..w1` is the object-time window, `shift` maps object ns to program ns.
    fn new(doc: &'d TtmlDocument, w0: i64, w1: i64, shift: i128) -> Result<Self, Abort> {
        let n = doc.nodes.len();
        let mut s = Source {
            doc,
            iv: vec![(0, 0); n],
            sweeps: Vec::new(),
            points: Vec::new(),
            meter: Meter { used: 0 },
            styles: Vec::new(),
            regions: Vec::new(),
            head_cache: None,
            mark: vec![0; doc.head.as_ref().map_or(0, |h| h.defs.len())],
            generation: 0,
        };
        s.sweeps.resize_with(n, Sweep::default);
        s.meter.nodes(n)?;
        if let Some(body) = doc.body {
            s.setup(body, w0, w1, shift);
        }
        Ok(s)
    }

    fn setup(&mut self, i: usize, w0: i64, w1: i64, shift: i128) {
        let doc = self.doc;
        let Some(el) = doc.element(i) else { return };
        let ab = el.begin.max(w0);
        let ae = el.end.unwrap_or(w1).min(w1);
        if ab >= ae {
            return;
        }
        // Within the window, so within the item on the program timeline: cannot fail, but an
        // impossible value just leaves the element inactive.
        let (Some(pb), Some(pe)) = (
            round_ms(i128::from(ab) + shift),
            round_ms(i128::from(ae) + shift),
        ) else {
            return;
        };
        if pb >= pe {
            return;
        }
        if let Some(slot) = self.iv.get_mut(i) {
            *slot = (pb, pe);
        }
        if el.kind != Kind::Br {
            self.points.push(pb);
            self.points.push(pe);
        }
        let mut by_begin = Vec::new();
        for (pos, &k) in el.kids.iter().enumerate() {
            match doc.nodes.get(k) {
                Some(BodyNode::Text { .. }) => {
                    if let Some(slot) = self.iv.get_mut(k) {
                        *slot = (pb, pe);
                    }
                    by_begin.push((pb, pos as u32));
                }
                Some(BodyNode::Element(_)) => {
                    self.setup(k, w0, w1, shift);
                    if let Some(&(kb, ke)) = self.iv.get(k) {
                        if kb < ke {
                            by_begin.push((kb, pos as u32));
                        }
                    }
                }
                None => {}
            }
        }
        by_begin.sort_unstable();
        if let Some(sw) = self.sweeps.get_mut(i) {
            sw.by_begin = by_begin;
        }
    }

    /// Bring the sweep of element `i` to time `a`: children that begin at or before `a` join,
    /// children that end at or before `a` leave for good (`a` never decreases).
    fn advance(&mut self, i: usize, a: i64) -> Result<(), Abort> {
        let doc = self.doc;
        let Some(el) = doc.element(i) else {
            return Ok(());
        };
        let Some(sw) = self.sweeps.get_mut(i) else {
            return Ok(());
        };
        let start = sw.alive.len();
        while let Some(&(kb, pos)) = sw.by_begin.get(sw.next) {
            if kb > a {
                break;
            }
            let ke = el
                .kids
                .get(pos as usize)
                .and_then(|&k| self.iv.get(k))
                .map_or(kb, |v| v.1);
            sw.alive.push((pos, ke));
            sw.next += 1;
        }
        let joined = sw.alive.len() - start;
        if joined > 0 {
            if let Some(tail) = sw.alive.get_mut(start..) {
                tail.sort_unstable();
            }
            // Two sorted runs: the stable sort merges them in linear time.
            sw.alive.sort();
        }
        sw.alive.retain(|&(_, ke)| ke > a);
        self.meter.nodes(joined)
    }

    /// Render the active children of element `i` over `[a, ..)` into `out`. Returns whether
    /// any non-blank text was written.
    fn render_kids(
        &mut self,
        i: usize,
        a: i64,
        out: &mut String,
        limit: usize,
    ) -> Result<bool, Abort> {
        self.advance(i, a)?;
        let doc = self.doc;
        let Some(el) = doc.element(i) else {
            return Ok(false);
        };
        let alive = match self.sweeps.get_mut(i) {
            Some(sw) => std::mem::take(&mut sw.alive),
            None => Vec::new(),
        };
        let mut text = false;
        let mut result = Ok(());
        for &(pos, _) in &alive {
            let Some(&k) = el.kids.get(pos as usize) else {
                continue;
            };
            let r = match doc.nodes.get(k) {
                Some(BodyNode::Text { esc, blank }) => {
                    text |= !blank;
                    self.meter
                        .nodes(1)
                        .and_then(|_| self.meter.bytes(esc.len()))
                        .and_then(|_| push_capped(out, esc, limit))
                }
                Some(BodyNode::Element(_)) => self.render_el(k, a, out, limit).map(|t| {
                    text |= t;
                }),
                None => Ok(()),
            };
            if r.is_err() {
                result = r;
                break;
            }
        }
        if let Some(sw) = self.sweeps.get_mut(i) {
            sw.alive = alive;
        }
        result.map(|_| text)
    }

    fn render_el(
        &mut self,
        i: usize,
        a: i64,
        out: &mut String,
        limit: usize,
    ) -> Result<bool, Abort> {
        let doc = self.doc;
        let Some(el) = doc.element(i) else {
            return Ok(false);
        };
        self.meter.nodes(1)?;
        self.meter.bytes(el.open.len() + el.close.len() + 2)?;
        let (mark, smark, rmark) = (out.len(), self.styles.len(), self.regions.len());
        push_capped(out, &el.open, limit)?;
        self.styles.extend_from_slice(&el.styles);
        self.regions.extend_from_slice(&el.regions);
        if el.kids.is_empty() {
            push_capped(out, "/>", limit)?;
            return Ok(false);
        }
        push_capped(out, ">", limit)?;
        let text = self.render_kids(i, a, out, limit)?;
        push_capped(out, &el.close, limit)?;
        if el.kind.needs_text() && !text {
            out.truncate(mark);
            self.styles.truncate(smark);
            self.regions.truncate(rmark);
        }
        Ok(text)
    }

    /// The head with only the definitions the rendered content refers to (style chaining
    /// followed; all regions when no region is referenced, so region semantics are unchanged).
    fn render_head(&mut self, head: &Head, limit: usize) -> Result<Arc<str>, Abort> {
        self.meter.nodes(self.styles.len() + self.regions.len())?;
        self.styles.sort_unstable();
        self.styles.dedup();
        self.regions.sort_unstable();
        self.regions.dedup();
        if let Some((s, r, h)) = &self.head_cache {
            if *s == self.styles && *r == self.regions {
                let h = h.clone();
                self.meter.bytes(h.len())?;
                return Ok(h);
            }
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.mark.iter_mut().for_each(|m| *m = 0);
            self.generation = 1;
        }
        let g = self.generation;
        let mut kept: Vec<u32> = Vec::new();
        let mut queue: Vec<u32> = Vec::new();
        let region_roots = if self.regions.is_empty() {
            &head.regions
        } else {
            &self.regions
        };
        for &d in head
            .always
            .iter()
            .chain(region_roots.iter())
            .chain(self.styles.iter())
        {
            if let Some(m) = self.mark.get_mut(d as usize) {
                if *m != g {
                    *m = g;
                    kept.push(d);
                    queue.push(d);
                }
            }
        }
        while let Some(d) = queue.pop() {
            let Some(def) = head.defs.get(d as usize) else {
                continue;
            };
            self.meter.charge(def.edges.len() as u64)?;
            for &t in &def.edges {
                if let Some(m) = self.mark.get_mut(t as usize) {
                    if *m != g {
                        *m = g;
                        kept.push(t);
                        queue.push(t);
                    }
                }
            }
        }
        kept.sort_unstable();
        self.meter.nodes(kept.len() + head.groups.len())?;
        let mut out = String::new();
        push_capped(&mut out, &head.open, limit)?;
        push_capped(&mut out, ">", limit)?;
        let mut k = 0;
        for group in &head.groups {
            push_capped(&mut out, &group.open, limit)?;
            let mut any = false;
            while let Some(&d) = kept.get(k) {
                if d >= group.end {
                    break;
                }
                k += 1;
                if d < group.first {
                    continue;
                }
                let Some(def) = head.defs.get(d as usize) else {
                    continue;
                };
                if !any {
                    push_capped(&mut out, ">", limit)?;
                    any = true;
                }
                push_capped(&mut out, &def.xml, limit)?;
            }
            if any {
                push_capped(&mut out, &group.close, limit)?;
            } else {
                push_capped(&mut out, "/>", limit)?;
            }
        }
        push_capped(&mut out, &head.close, limit)?;
        self.meter.bytes(out.len())?;
        let h: Arc<str> = Arc::from(out);
        self.head_cache = Some((self.styles.clone(), self.regions.clone(), h.clone()));
        Ok(h)
    }

    /// The document for `[a, b)`, `None` if no text is active.
    fn render(&mut self, a: i64, b: i64) -> Result<Option<Arc<Template>>, Abort> {
        let doc = self.doc;
        let Some(body_i) = doc.body else {
            return Ok(None);
        };
        let Some(body) = doc.element(body_i) else {
            return Ok(None);
        };
        let Some(&(bb, be)) = self.iv.get(body_i) else {
            return Ok(None);
        };
        if !(bb < be && bb <= a && b <= be) {
            return Ok(None);
        }
        let fixed = XML_DECL.len()
            + doc.root_open.len()
            + 1
            + body.open.len()
            + TIMING_SLOT_MAX
            + 1
            + body.close.len()
            + doc.root_close.len();
        self.meter.nodes(1)?;
        self.meter.bytes(fixed)?;
        let limit = MAX_TTML_DOCUMENT_BYTES
            .checked_sub(fixed)
            .ok_or(Abort::TooLarge(fixed))?;
        self.styles.clear();
        self.regions.clear();
        self.styles.extend_from_slice(&body.styles);
        self.regions.extend_from_slice(&body.regions);
        let mut content = String::new();
        if !self.render_kids(body_i, a, &mut content, limit)? {
            return Ok(None);
        }
        let head = match &doc.head {
            Some(h) => self.render_head(h, limit.saturating_sub(content.len()))?,
            None => Arc::from(""),
        };
        let mut pre = String::with_capacity(fixed + head.len());
        pre.push_str(XML_DECL);
        pre.push_str(&doc.root_open);
        pre.push('>');
        pre.push_str(&head);
        pre.push_str(&body.open);
        let mut post = String::with_capacity(content.len() + 32);
        post.push('>');
        post.push_str(&content);
        post.push_str(&body.close);
        post.push_str(&doc.root_close);
        let total = pre.len() + post.len() + TIMING_SLOT_MAX;
        if total > MAX_TTML_DOCUMENT_BYTES {
            return Err(Abort::TooLarge(total));
        }
        self.meter.bytes(pre.len() + post.len())?;
        Ok(Some(Arc::new(Template { pre, post })))
    }
}

/// Turn the TTML segments of one subtitle track of one item into contiguous documents on the
/// program timeline covering exactly the item (`[program_start, program_start + out - in)`,
/// rounded to ms), each at most 5 s long, with empty documents where there is no text.
///
/// Per segment: document times are object time; `+ ts_offset` gives flow time; `- in +
/// program_start` gives program time. The content is clipped to the segment's timerange, its
/// `object_timerange` and the item's in/out. Where segments overlap, the earlier one wins.
///
/// A segment that is not UTF-8, fails to parse or uses unsupported TTML is reported in
/// [`ItemSubtitles::errors`] and its whole stretch gets empty documents. A segment that
/// yields a document over [`MAX_TTML_DOCUMENT_BYTES`] or exceeds [`MAX_SEGMENT_WORK`] is
/// reported the same way; documents cut from it before that point are kept and the rest of
/// its stretch gets empty documents. The track never stalls.
///
/// Errors only for an invalid placement: `out <= in`, a negative program start, an item longer
/// than [`MAX_ITEM_DURATION_NS`], or a program end beyond `i64` ns.
pub fn item_documents(
    segments: &[TtmlInput],
    placement: &ItemPlacement,
) -> Result<ItemSubtitles, TtmlError> {
    run(segments, placement, &mut 0)
}

/// Largest work any one segment used (tests check the realistic case has headroom).
#[cfg(test)]
pub(super) fn work_used(segments: &[TtmlInput], placement: &ItemPlacement) -> u64 {
    let mut used = 0;
    let _ = run(segments, placement, &mut used);
    used
}

fn run(
    segments: &[TtmlInput],
    placement: &ItemPlacement,
    max_used: &mut u64,
) -> Result<ItemSubtitles, TtmlError> {
    let ItemPlacement {
        in_ns,
        out_ns,
        program_start_ns,
    } = *placement;
    let bad = || {
        TtmlError::Placement(format!(
            "in {in_ns} out {out_ns} program start {program_start_ns}"
        ))
    };
    let dur = i128::from(out_ns) - i128::from(in_ns);
    if dur <= 0 || dur > i128::from(MAX_ITEM_DURATION_NS) || program_start_ns < 0 {
        return Err(bad());
    }
    let shift_flow = i128::from(program_start_ns) - i128::from(in_ns);
    let lo = round_ms(i128::from(program_start_ns)).ok_or_else(bad)?;
    let hi = round_ms(i128::from(out_ns) + shift_flow).ok_or_else(bad)?;
    if hi > MAX_MS {
        return Err(bad());
    }

    let mut order: Vec<usize> = (0..segments.len()).collect();
    order.sort_by_key(|&i| {
        segments
            .get(i)
            .map_or((i64::MAX, i64::MAX, i), |s| (s.start_ns, s.end_ns, i))
    });

    let mut errors: Vec<SegmentError> = Vec::new();
    let mut out = Emitter {
        docs: Vec::new(),
        run: None,
    };
    let mut t = lo;
    let mut covered_to = i64::MIN;
    for i in order {
        let Some(s) = segments.get(i) else { continue };
        let mut f0 = s.start_ns.max(in_ns).max(covered_to);
        let mut f1 = s.end_ns.min(out_ns);
        if let Some((o0, o1)) = s.object_range_ns {
            // Saturation only moves a clip bound beyond every representable time.
            f0 = f0.max(o0.saturating_add(s.ts_offset_ns));
            f1 = f1.min(o1.saturating_add(s.ts_offset_ns));
        }
        if f0 >= f1 {
            continue;
        }
        covered_to = f1;
        // f0, f1 lie in [in, out], so these fit (checked regardless).
        let (Some(wa), Some(wb)) = (
            round_ms(i128::from(f0) + shift_flow),
            round_ms(i128::from(f1) + shift_flow),
        ) else {
            continue;
        };
        let wa = wa.max(t);
        if wa >= wb {
            continue;
        }
        let mut fail = |error: TtmlError| errors.push(SegmentError { index: i, error });
        let doc = match parse_segment(s.data) {
            Ok(d) => d,
            Err(e) => {
                fail(e);
                continue; // the gap is filled with empty documents
            }
        };
        let (Some(w0), Some(w1)) = (
            f0.checked_sub(s.ts_offset_ns),
            f1.checked_sub(s.ts_offset_ns),
        ) else {
            fail(TtmlError::Placement(format!(
                "segment {i}: object time out of range for ts_offset {}",
                s.ts_offset_ns
            )));
            continue;
        };
        let shift = i128::from(s.ts_offset_ns) + shift_flow;
        out.push(t, wa, None);
        t = wb;
        let mut src = match Source::new(&doc, w0, w1, shift) {
            Ok(src) => src,
            Err(abort) => {
                fail(abort.into_error());
                out.push(wa, wb, None);
                continue;
            }
        };
        let mut points = std::mem::take(&mut src.points);
        points.push(wa);
        points.push(wb);
        points.retain(|&p| p >= wa && p <= wb);
        points.sort_unstable();
        points.dedup();
        for w in points.windows(2) {
            let (a, b) = match *w {
                [a, b] => (a, b),
                _ => continue,
            };
            let rendered = src.render(a, b).and_then(|c| {
                src.meter.charge(out.compare_cost(&c))?;
                Ok(c)
            });
            match rendered {
                Ok(content) => out.push(a, b, content),
                Err(abort) => {
                    fail(abort.into_error());
                    out.push(a, wb, None);
                    break;
                }
            }
        }
        *max_used = (*max_used).max(src.meter.used);
    }
    out.push(t, hi, None);
    out.flush();
    errors.sort_by_key(|e| e.index);
    Ok(ItemSubtitles {
        documents: out.docs,
        errors,
    })
}

fn parse_segment(data: &[u8]) -> Result<TtmlDocument, TtmlError> {
    if data.len() > MAX_INPUT_BYTES {
        return Err(TtmlError::TooLarge {
            bytes: data.len(),
            max: MAX_INPUT_BYTES,
        });
    }
    let s = std::str::from_utf8(data).map_err(|e| TtmlError::Xml {
        offset: e.valid_up_to(),
        reason: "invalid UTF-8".into(),
    })?;
    TtmlDocument::parse(s)
}
