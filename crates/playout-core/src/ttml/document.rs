//! TTML documents from TAMS segments: timing, re-timing onto the program timeline, clipping,
//! and splitting into short self-contained documents (EN 303 560 §5.2.3.3, §5.2.3.5).

use std::collections::{HashMap, HashSet};

use super::pes::MAX_TTML_DOCUMENT_BYTES;
use super::time::{parse_multiplier, parse_param, parse_time, TimeParams};
use super::xml::{self, Element, Node, NS_XML};
use super::{TtmlError, EMPTY_DOCUMENT, MAX_DOCUMENT_DURATION_MS, NS_TT, NS_TTP};

const NS_PER_MS: i128 = 1_000_000;
/// Longest ` begin="<clock>" end="<clock>"` (13-digit hours for the largest i64 ms).
const TIMING_SLOT_MAX: usize = 64;
/// Most begin/end points (two per timed element, counted before de-duplication) one segment
/// may contribute inside the item window; a real hour-long programme has a few thousand cues.
/// This bounds the number of documents, not the work per document: see [`MAX_RENDER_WORK`].
pub const MAX_CHANGE_POINTS: usize = 20_000;
/// Most rendering work one segment may cause, summed over all documents cut from it: one unit
/// per node (element or text) visited while extracting the active content, one per head
/// definition or other head node visited while pruning the head, and one per
/// [`RENDER_BYTES_PER_UNIT`] bytes of serialised document. A segment that exceeds it is
/// reported as [`TtmlError::Unsupported`] and the rest of its stretch gets empty documents.
/// A real hour-long programme in one segment needs well under a tenth of this.
pub const MAX_RENDER_WORK: usize = 2_000_000;
/// Serialised bytes per unit of [`MAX_RENDER_WORK`].
pub const RENDER_BYTES_PER_UNIT: usize = 32;

/// A parsed TTML document (`ttp:timeBase="media"`, `par` time containers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtmlDocument {
    root: Element,
    params: TimeParams,
}

impl TtmlDocument {
    /// Parse and check a TTML document. Errors on malformed XML, a root that is not
    /// `{http://www.w3.org/ns/ttml}tt`, a time base other than `media`, `timeContainer="seq"`,
    /// bad `ttp:*` parameters, more than one `head` or `body`, or a bad time expression.
    pub fn parse(input: &str) -> Result<Self, TtmlError> {
        let root = xml::parse(input)?;
        if !root.is(NS_TT, "tt") {
            return Err(TtmlError::NotTtml(format!(
                "root element is {{{}}}{}, expected {{{NS_TT}}}tt",
                root.ns, root.local
            )));
        }
        if let Some(tb) = root.attr(NS_TTP, "timeBase") {
            if tb.trim() != "media" {
                return Err(TtmlError::Unsupported(format!(
                    "ttp:timeBase {tb:?} (only \"media\")"
                )));
            }
        }
        let mut params = TimeParams::default();
        if let Some(v) = root.attr(NS_TTP, "frameRate") {
            params.frame_rate = parse_param("ttp:frameRate", v)?;
            params.frame_rate_given = true;
        }
        if let Some(v) = root.attr(NS_TTP, "frameRateMultiplier") {
            params.frame_rate_multiplier = parse_multiplier(v)?;
        }
        if let Some(v) = root.attr(NS_TTP, "subFrameRate") {
            params.sub_frame_rate = parse_param("ttp:subFrameRate", v)?;
        }
        if let Some(v) = root.attr(NS_TTP, "tickRate") {
            params.tick_rate = Some(parse_param("ttp:tickRate", v)?);
        }
        for name in ["head", "body"] {
            if root.child_elements().filter(|e| e.is(NS_TT, name)).count() > 1 {
                return Err(TtmlError::NotTtml(format!("more than one <{name}>")));
            }
        }
        let doc = TtmlDocument { root, params };
        // Validate every timing attribute up front, so errors surface at parse time.
        if let Some(body) = doc.body() {
            natural_times(body, 0, None, &doc.params, &mut |_, _, _| {})?;
        }
        Ok(doc)
    }

    /// Timing parameters read from the root element.
    pub fn params(&self) -> &TimeParams {
        &self.params
    }

    fn body(&self) -> Option<&Element> {
        self.root.child_elements().find(|e| e.is(NS_TT, "body"))
    }

    fn head(&self) -> Option<&Element> {
        self.root.child_elements().find(|e| e.is(NS_TT, "head"))
    }

    /// Active intervals in document (object) time of every timed element of `body`, in
    /// document order: `(xml:id or local name, begin_ns, end_ns)`; `None` = open end.
    pub fn intervals(&self) -> Vec<(String, i64, Option<i64>)> {
        let mut v = Vec::new();
        if let Some(body) = self.body() {
            // Already validated in `parse`.
            let _ = natural_times(body, 0, None, &self.params, &mut |el, b, e| {
                let name = el
                    .attr(NS_XML, "id")
                    .map(str::to_string)
                    .unwrap_or_else(|| el.local.clone());
                v.push((name, b, e));
            });
        }
        v
    }
}

fn is_timed(el: &Element) -> bool {
    el.ns == NS_TT && matches!(el.local.as_str(), "body" | "div" | "p" | "span" | "set")
}

/// TTML1 §10.4 (par containers only): begin/end are offsets from the parent's begin, `dur`
/// from the element's own begin; without `end`/`dur` an element lasts as long as its parent;
/// every interval is clipped to the parent's. Calls `f` for every timed element.
fn natural_times(
    el: &Element,
    pb: i64,
    pe: Option<i64>,
    p: &TimeParams,
    f: &mut dyn FnMut(&Element, i64, Option<i64>),
) -> Result<(), TtmlError> {
    let (b, e) = element_interval(el, pb, pe, p)?;
    if is_timed(el) {
        f(el, b, e);
    }
    for c in el.child_elements() {
        natural_times(c, b, e, p, f)?;
    }
    Ok(())
}

fn element_interval(
    el: &Element,
    pb: i64,
    pe: Option<i64>,
    p: &TimeParams,
) -> Result<(i64, Option<i64>), TtmlError> {
    if !is_timed(el) {
        return Ok((pb, pe));
    }
    match el.attr("", "timeContainer").map(str::trim) {
        None | Some("par") => {}
        Some("seq") => {
            return Err(TtmlError::Unsupported(
                "timeContainer=\"seq\" (only par)".into(),
            ))
        }
        Some(other) => {
            return Err(TtmlError::NotTtml(format!(
                "invalid timeContainer {other:?}"
            )))
        }
    }
    let begin = el.attr("", "begin").map(|v| parse_time(v, p)).transpose()?;
    let end = el.attr("", "end").map(|v| parse_time(v, p)).transpose()?;
    let dur = el.attr("", "dur").map(|v| parse_time(v, p)).transpose()?;
    let b = pb.saturating_add(begin.unwrap_or(0));
    let mut e = match (
        end.map(|x| pb.saturating_add(x)),
        dur.map(|d| b.saturating_add(d)),
    ) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    };
    if let Some(pe) = pe {
        e = Some(e.map_or(pe, |x| x.min(pe)));
    }
    let b = match e {
        Some(e) => b.min(e),
        None => b,
    };
    Ok((b, e))
}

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
    /// The TTML document (UTF-8).
    pub xml: &'a str,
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

/// One self-contained TTML document ready for the packetiser.
///
/// Times are on the program timeline, whole milliseconds. Non-empty documents carry
/// `begin`/`end` on `body` in clock time (`hh:mm:ss.mmm`) on the same timeline, so the pipeline
/// uses `begin_ns` as buffer PTS and `segment_mediatime = begin_ns / 100 us`
/// ([`segment_mediatime`](Self::segment_mediatime)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleDocument {
    /// Start on the program timeline (ns, multiple of 1 ms).
    pub begin_ns: i64,
    /// End on the program timeline (ns, multiple of 1 ms); at most 5 s after `begin_ns`.
    pub end_ns: i64,
    /// The document bytes (UTF-8), at most [`MAX_TTML_DOCUMENT_BYTES`].
    pub xml: String,
    /// True for the empty document ([`EMPTY_DOCUMENT`]).
    pub empty: bool,
}

impl SubtitleDocument {
    /// `segment_mediatime` (EN 303 560 table 16) in 100 us units: `begin_ns / 100_000`.
    pub fn segment_mediatime(&self) -> u64 {
        (self.begin_ns.max(0) / 100_000) as u64
    }

    /// The EN 303 560 `PES_data_field` for this document.
    pub fn pes_data_field(&self) -> Result<Vec<u8>, super::PesError> {
        super::pes_data_field(self.segment_mediatime(), self.xml.as_bytes())
    }
}

/// A segment whose document could not be used; its stretch was filled with empty documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentError {
    /// Index of the segment in the input slice.
    pub index: usize,
    /// Why it was skipped.
    pub error: TtmlError,
}

/// Result of [`item_documents`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSubtitles {
    /// Contiguous documents covering the whole item, each at most 5 s long.
    pub documents: Vec<SubtitleDocument>,
    /// Segments skipped (malformed, unsupported or too large); logged by the caller.
    pub errors: Vec<SegmentError>,
}

fn round_ms(ns: i128) -> i64 {
    (ns + NS_PER_MS / 2)
        .div_euclid(NS_PER_MS)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// An element with its active interval on the program timeline (ms); `b >= e` = never active.
///
/// Documents are cut at increasing program times, so each element keeps a sweep over its
/// element children: `by_begin` (children that are ever active, by begin), a cursor into it
/// and the `alive` ones (begun, not yet ended, in document order). Visiting an element then
/// costs its alive children and text, not all its children.
struct TimedEl<'a> {
    el: &'a Element,
    b: i64,
    e: i64,
    children: Vec<TimedNode<'a>>,
    /// `(begin, index in children)` of element children with `b < e`, sorted.
    by_begin: Vec<(i64, usize)>,
    /// Next entry of `by_begin` not yet moved to `alive`.
    next: usize,
    /// `(index in children, end)` of begun element children, sorted by index.
    alive: Vec<(usize, i64)>,
    /// Indices of text children, in order.
    texts: Vec<usize>,
}

enum TimedNode<'a> {
    El(TimedEl<'a>),
    Text(&'a str),
}

/// `body` and `div` have no character content in TTML (content model of block containers),
/// so whitespace-only text between their children is formatting and is dropped.
fn is_block_container(el: &Element) -> bool {
    el.ns == NS_TT && matches!(el.local.as_str(), "body" | "div")
}

fn is_blank(t: &str) -> bool {
    t.trim().is_empty()
}

/// Build the timed tree: natural interval, clipped to the object window `[w0, w1)`, shifted by
/// `shift` (object ns -> program ns), rounded to ms.
#[allow(clippy::too_many_arguments)]
fn timed<'a>(
    el: &'a Element,
    pb: i64,
    pe: Option<i64>,
    w0: i64,
    w1: i64,
    shift: i128,
    p: &TimeParams,
    points: &mut Vec<i64>,
) -> Result<TimedEl<'a>, TtmlError> {
    let (b, e) = element_interval(el, pb, pe, p)?;
    let ab = b.max(w0);
    let ae = e.unwrap_or(w1).min(w1);
    let (pb_ms, pe_ms) = if ab < ae {
        let x = (round_ms(ab as i128 + shift), round_ms(ae as i128 + shift));
        if is_timed(el) && x.0 < x.1 {
            points.push(x.0);
            points.push(x.1);
        }
        x
    } else {
        (0, 0)
    };
    let block = is_block_container(el);
    let mut children = Vec::with_capacity(el.children.len());
    let mut by_begin = Vec::new();
    let mut texts = Vec::new();
    for c in &el.children {
        match c {
            Node::Element(ce) => {
                let t = timed(ce, b, e, w0, w1, shift, p, points)?;
                if t.b < t.e {
                    by_begin.push((t.b, children.len()));
                }
                children.push(TimedNode::El(t));
            }
            Node::Text(t) if block && is_blank(t) => {}
            Node::Text(t) => {
                texts.push(children.len());
                children.push(TimedNode::Text(t));
            }
        }
    }
    by_begin.sort_unstable();
    Ok(TimedEl {
        el,
        b: pb_ms,
        e: pe_ms,
        children,
        by_begin,
        next: 0,
        alive: Vec::new(),
        texts,
    })
}

const TIMING_ATTRS: [&str; 4] = ["begin", "end", "dur", "timeContainer"];

/// Copy of `t` restricted to what is active over the whole of `[a, b)`, timing removed, and
/// whether it contains non-blank text. `div`/`p` without text are dropped. Successive calls on
/// the same tree must have non-decreasing `a`. Adds the nodes visited to `work`.
fn extract(t: &mut TimedEl, a: i64, b: i64, work: &mut usize) -> Option<(Element, bool)> {
    if !(t.b < t.e && t.b <= a && b <= t.e) {
        return None;
    }
    let TimedEl {
        el: src,
        children,
        by_begin,
        next,
        alive,
        texts,
        ..
    } = t;
    // Advance the sweep: children that have begun join, children that have ended leave for
    // good (`a` never decreases, so an ended child is never active again).
    let mut joined = false;
    while let Some(&(cb, i)) = by_begin.get(*next) {
        if cb > a {
            break;
        }
        if let TimedNode::El(ct) = &children[i] {
            alive.push((i, ct.e));
            joined = true;
        }
        *next += 1;
    }
    alive.retain(|&(_, ce)| ce > a);
    if joined {
        alive.sort_unstable();
    }
    *work = work.saturating_add(1 + alive.len() + texts.len());

    let mut el = Element {
        qname: src.qname.clone(),
        ns: src.ns.clone(),
        local: src.local.clone(),
        attrs: src
            .attrs
            .iter()
            .filter(|at| !(at.ns.is_empty() && TIMING_ATTRS.contains(&at.local.as_str())))
            .cloned()
            .collect(),
        children: Vec::new(),
    };
    let mut text = false;
    // Merge alive element children and text children in document order.
    let (mut ai, mut ti) = (0, 0);
    loop {
        let na = alive.get(ai).map(|x| x.0);
        let nt = texts.get(ti).copied();
        let i = match (na, nt) {
            (Some(x), Some(y)) if y < x => {
                ti += 1;
                y
            }
            (Some(x), _) => {
                ai += 1;
                x
            }
            (None, Some(y)) => {
                ti += 1;
                y
            }
            (None, None) => break,
        };
        match &mut children[i] {
            TimedNode::Text(s) => {
                text |= !is_blank(s);
                el.children.push(Node::Text((*s).to_string()));
            }
            TimedNode::El(ct) => {
                if let Some((ce, ct_text)) = extract(ct, a, b, work) {
                    text |= ct_text;
                    el.children.push(Node::Element(ce));
                }
            }
        }
    }
    if el.ns == NS_TT && matches!(el.local.as_str(), "div" | "p") && !text {
        return None;
    }
    Some((el, text))
}

fn xml_id(el: &Element) -> Option<&str> {
    el.attr(NS_XML, "id")
}

/// IDREFS of attribute `local` on TTML elements of the subtree of `el`.
fn collect_idrefs<'x>(el: &'x Element, local: &str, out: &mut Vec<&'x str>) {
    if el.ns == NS_TT {
        if let Some(v) = el.attr("", local) {
            out.extend(v.split_ascii_whitespace());
        }
    }
    for c in el.child_elements() {
        collect_idrefs(c, local, out);
    }
}

/// `(index in head.children, index in the group's children)`.
type HeadPos = (usize, usize);

/// Style and region definitions of a `head`, indexed once per segment so pruning per document
/// is linear in what it keeps.
struct HeadIndex<'a> {
    head: &'a Element,
    /// `style` definitions by `xml:id`.
    styles: HashMap<&'a str, Vec<HeadPos>>,
    /// Styles each `style` id refers to (style chaining, nested styles).
    style_refs: HashMap<&'a str, Vec<&'a str>>,
    /// `region` definitions by `xml:id`.
    regions_by_id: HashMap<&'a str, Vec<usize>>,
    /// Every `region` definition: position and the styles it refers to.
    regions: Vec<(HeadPos, Vec<&'a str>)>,
    /// Other nodes of the `styling`/`layout` groups (kept as is; blank text dropped).
    other: Vec<HeadPos>,
}

fn is_def_group(el: &Element) -> bool {
    el.is(NS_TT, "styling") || el.is(NS_TT, "layout")
}

impl<'a> HeadIndex<'a> {
    fn new(head: &'a Element) -> Self {
        let mut ix = HeadIndex {
            head,
            styles: HashMap::new(),
            style_refs: HashMap::new(),
            regions_by_id: HashMap::new(),
            regions: Vec::new(),
            other: Vec::new(),
        };
        for (g, gn) in head.children.iter().enumerate() {
            let Node::Element(group) = gn else { continue };
            if !is_def_group(group) {
                continue;
            }
            for (c, n) in group.children.iter().enumerate() {
                match n {
                    Node::Element(d) if d.is(NS_TT, "style") => {
                        // A style without xml:id cannot be referenced: dropped.
                        if let Some(id) = xml_id(d) {
                            ix.styles.entry(id).or_default().push((g, c));
                            collect_idrefs(d, "style", ix.style_refs.entry(id).or_default());
                        }
                    }
                    Node::Element(d) if d.is(NS_TT, "region") => {
                        if let Some(id) = xml_id(d) {
                            ix.regions_by_id
                                .entry(id)
                                .or_default()
                                .push(ix.regions.len());
                        }
                        let mut refs = Vec::new();
                        collect_idrefs(d, "style", &mut refs);
                        ix.regions.push(((g, c), refs));
                    }
                    Node::Text(t) if is_blank(t) => {}
                    _ => ix.other.push((g, c)),
                }
            }
        }
        ix
    }

    /// `head` with only the `style`/`region` definitions that `body` refers to (directly or
    /// through style chaining). If the body refers to no region at all, all regions are kept
    /// so region semantics stay unchanged. Other head content is kept as is. Adds the nodes
    /// visited to `work`.
    fn prune(&self, body: &Element, work: &mut usize) -> Element {
        let mut style_ids = Vec::new();
        let mut region_ids = Vec::new();
        collect_idrefs(body, "style", &mut style_ids);
        collect_idrefs(body, "region", &mut region_ids);
        let kept_regions: Vec<usize> = if region_ids.is_empty() {
            (0..self.regions.len()).collect()
        } else {
            let mut seen = HashSet::new();
            region_ids
                .into_iter()
                .filter(|id| seen.insert(*id))
                .flat_map(|id| self.regions_by_id.get(id).into_iter().flatten().copied())
                .collect()
        };
        let mut keep: Vec<HeadPos> = self.other.clone();
        let mut queue = style_ids;
        for r in kept_regions {
            let (pos, refs) = &self.regions[r];
            keep.push(*pos);
            queue.extend(refs.iter().copied());
        }
        // Style closure: each style id is expanded once.
        let mut seen: HashSet<&str> = HashSet::new();
        let mut steps = 0usize;
        while let Some(id) = queue.pop() {
            steps += 1;
            if !seen.insert(id) {
                continue;
            }
            if let Some(pos) = self.styles.get(id) {
                keep.extend(pos.iter().copied());
            }
            if let Some(refs) = self.style_refs.get(id) {
                queue.extend(refs.iter().copied());
            }
        }
        keep.sort_unstable();
        keep.dedup();
        *work = work.saturating_add(steps + keep.len() + self.head.children.len());

        let mut out = Element {
            qname: self.head.qname.clone(),
            ns: self.head.ns.clone(),
            local: self.head.local.clone(),
            attrs: self.head.attrs.clone(),
            children: Vec::with_capacity(self.head.children.len()),
        };
        let mut k = 0;
        for (g, gn) in self.head.children.iter().enumerate() {
            match gn {
                Node::Element(group) if is_def_group(group) => {
                    let mut pruned = Element {
                        qname: group.qname.clone(),
                        ns: group.ns.clone(),
                        local: group.local.clone(),
                        attrs: group.attrs.clone(),
                        children: Vec::new(),
                    };
                    while let Some(&(kg, kc)) = keep.get(k) {
                        if kg != g {
                            break;
                        }
                        pruned.children.push(group.children[kc].clone());
                        k += 1;
                    }
                    out.children.push(Node::Element(pruned));
                }
                other => out.children.push(other.clone()),
            }
        }
        out
    }
}

/// A non-empty document around the body-begin/end slot: `pre` + timing + `post`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Template {
    pre: String,
    post: String,
}

/// The document for `[a, b)` of `src`, `None` if nothing with text is active. Errors when the
/// document would not fit one PES or the segment exceeds [`MAX_RENDER_WORK`].
fn render_template(src: &mut Source, a: i64, b: i64) -> Result<Option<Template>, TtmlError> {
    let mut work = 0usize;
    let body = extract(&mut src.tree, a, b, &mut work);
    let template = match body {
        Some((body, true)) => {
            let mut pre = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
            src.doc.root.write_open_tag(&mut pre);
            pre.push('>');
            if let Some(head) = &src.head {
                head.prune(&body, &mut work).write(&mut pre);
            }
            body.write_open_tag(&mut pre);
            let mut post = String::from(">");
            for c in &body.children {
                match c {
                    Node::Element(e) => e.write(&mut post),
                    Node::Text(t) => xml::escape_text(t, &mut post),
                }
            }
            post.push_str("</");
            post.push_str(&body.qname);
            post.push_str("></");
            post.push_str(&src.doc.root.qname);
            post.push('>');
            Some(Template { pre, post })
        }
        _ => None,
    };
    let bytes = template
        .as_ref()
        .map_or(0, |t| t.pre.len() + t.post.len() + TIMING_SLOT_MAX);
    src.work = src
        .work
        .saturating_add(work)
        .saturating_add(bytes / RENDER_BYTES_PER_UNIT);
    if bytes > MAX_TTML_DOCUMENT_BYTES {
        return Err(TtmlError::DocumentTooLarge {
            bytes,
            max: MAX_TTML_DOCUMENT_BYTES,
        });
    }
    if src.work > MAX_RENDER_WORK {
        return Err(TtmlError::Unsupported(format!(
            "rendering needs more than {MAX_RENDER_WORK} work units (too many nodes active \
             across too many change points)"
        )));
    }
    Ok(template)
}

/// `hh:mm:ss.mmm` (hours at least two digits).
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

fn empty_doc(a: i64, b: i64) -> SubtitleDocument {
    SubtitleDocument {
        begin_ns: a.saturating_mul(1_000_000),
        end_ns: b.saturating_mul(1_000_000),
        xml: EMPTY_DOCUMENT.to_string(),
        empty: true,
    }
}

/// Split `[a, b)` (ms) into pieces of at most [`MAX_DOCUMENT_DURATION_MS`].
fn chunks(a: i64, b: i64) -> impl Iterator<Item = (i64, i64)> {
    let mut x = a;
    std::iter::from_fn(move || {
        if x >= b {
            return None;
        }
        let y = b.min(x.saturating_add(MAX_DOCUMENT_DURATION_MS));
        let r = (x, y);
        x = y;
        Some(r)
    })
}

/// Empty documents (EN 303 560 §5.2.3.5) covering `[from_ns, to_ns)` on the program timeline,
/// at most 5 s each, e.g. for black/silence between items. Bounds are rounded to whole ms and
/// clamped at 0.
pub fn empty_documents(from_ns: i64, to_ns: i64) -> Vec<SubtitleDocument> {
    let a = round_ms(from_ns.max(0) as i128);
    let b = round_ms(to_ns.max(0) as i128);
    chunks(a, b).map(|(x, y)| empty_doc(x, y)).collect()
}

struct Source<'a> {
    index: usize,
    doc: &'a TtmlDocument,
    /// Window on the program timeline (ms).
    wa: i64,
    wb: i64,
    tree: TimedEl<'a>,
    head: Option<HeadIndex<'a>>,
    /// Rendering work spent so far (see [`MAX_RENDER_WORK`]).
    work: usize,
    /// Set after an error: the rest of the window gets empty documents.
    failed: bool,
}

/// Turn the TTML segments of one subtitle track of one item into contiguous documents on the
/// program timeline covering exactly the item (`[program_start, program_start + out - in)`,
/// rounded to ms), each at most 5 s long, with empty documents where there is no text.
///
/// Per segment: document times are object time; `+ ts_offset` gives flow time; the content is
/// clipped to the segment's timerange, its `object_timerange` and the item's in/out. Where
/// segments overlap, the earlier one wins. A segment that fails to parse, uses unsupported
/// TTML or has more than [`MAX_CHANGE_POINTS`] change points is reported in
/// [`ItemSubtitles::errors`] and its whole stretch gets empty documents. A segment that yields
/// a document over [`MAX_TTML_DOCUMENT_BYTES`] or exceeds [`MAX_RENDER_WORK`] is reported the
/// same way; documents cut from it before that point are kept and the rest of its stretch gets
/// empty documents. Total work is therefore bounded per segment.
///
/// Errors only for an invalid placement (`out <= in`, negative program start, or a program end
/// beyond `i64` ns).
pub fn item_documents(
    segments: &[TtmlInput],
    placement: &ItemPlacement,
) -> Result<ItemSubtitles, TtmlError> {
    let ItemPlacement {
        in_ns,
        out_ns,
        program_start_ns,
    } = *placement;
    let end_fits = (out_ns as i128 - in_ns as i128 + program_start_ns as i128) <= i64::MAX as i128;
    if out_ns <= in_ns || program_start_ns < 0 || !end_fits {
        return Err(TtmlError::Placement(format!(
            "in {in_ns} out {out_ns} program start {program_start_ns}"
        )));
    }
    let shift_flow: i128 = program_start_ns as i128 - in_ns as i128;
    let lo = round_ms(program_start_ns as i128);
    let hi = round_ms(out_ns as i128 + shift_flow);

    let mut order: Vec<usize> = (0..segments.len()).collect();
    order.sort_by_key(|&i| (segments[i].start_ns, segments[i].end_ns));

    let mut errors = Vec::new();
    // (index, doc, object window, ts_offset)
    let mut parsed: Vec<(usize, TtmlDocument, i64, i64, i64)> = Vec::new();
    let mut covered_to = i64::MIN;
    for i in order {
        let s = &segments[i];
        let mut f0 = s.start_ns.max(in_ns).max(covered_to);
        let mut f1 = s.end_ns.min(out_ns);
        if let Some((o0, o1)) = s.object_range_ns {
            f0 = f0.max(o0.saturating_add(s.ts_offset_ns));
            f1 = f1.min(o1.saturating_add(s.ts_offset_ns));
        }
        if f0 >= f1 {
            continue;
        }
        covered_to = covered_to.max(f1);
        match TtmlDocument::parse(s.xml) {
            Ok(doc) => parsed.push((
                i,
                doc,
                f0.saturating_sub(s.ts_offset_ns),
                f1.saturating_sub(s.ts_offset_ns),
                s.ts_offset_ns,
            )),
            Err(error) => errors.push(SegmentError { index: i, error }),
        }
    }

    let mut points = vec![lo, hi];
    let mut sources = Vec::new();
    for (index, doc, w0, w1, ts) in &parsed {
        let shift = *ts as i128 + shift_flow;
        let wa = round_ms(*w0 as i128 + shift);
        let wb = round_ms(*w1 as i128 + shift);
        let Some(body) = doc.body() else { continue };
        let mut pts = Vec::new();
        let res = timed(body, 0, None, *w0, *w1, shift, &doc.params, &mut pts).and_then(|t| {
            if pts.len() > MAX_CHANGE_POINTS {
                Err(TtmlError::Unsupported(format!(
                    "more than {} timed elements active in the item window",
                    MAX_CHANGE_POINTS / 2
                )))
            } else {
                Ok(t)
            }
        });
        match res {
            Ok(tree) => {
                points.push(wa);
                points.push(wb);
                points.extend(pts);
                sources.push(Source {
                    index: *index,
                    doc,
                    wa,
                    wb,
                    tree,
                    head: doc.head().map(HeadIndex::new),
                    work: 0,
                    failed: false,
                });
            }
            Err(error) => errors.push(SegmentError {
                index: *index,
                error,
            }),
        }
    }
    points.retain(|&p| p >= lo && p <= hi);
    points.sort_unstable();
    points.dedup();

    // Content per elementary interval, merged when identical.
    let mut runs: Vec<(i64, i64, Option<Template>)> = Vec::new();
    for w in points.windows(2) {
        let (a, b) = (w[0], w[1]);
        let mut content = None;
        if let Some(src) = sources.iter_mut().find(|s| s.wa <= a && b <= s.wb) {
            if !src.failed {
                match render_template(src, a, b) {
                    Ok(t) => content = t,
                    Err(error) => {
                        src.failed = true;
                        errors.push(SegmentError {
                            index: src.index,
                            error,
                        });
                    }
                }
            }
        }
        match runs.last_mut() {
            Some(last) if last.1 == a && last.2 == content => last.1 = b,
            _ => runs.push((a, b, content)),
        }
    }

    let mut documents = Vec::new();
    for (a, b, content) in runs {
        for (x, y) in chunks(a, b) {
            documents.push(match &content {
                None => empty_doc(x, y),
                Some(t) => SubtitleDocument {
                    begin_ns: x.saturating_mul(1_000_000),
                    end_ns: y.saturating_mul(1_000_000),
                    xml: format!(
                        "{} begin=\"{}\" end=\"{}\"{}",
                        t.pre,
                        clock_time(x),
                        clock_time(y),
                        t.post
                    ),
                    empty: false,
                },
            });
        }
    }
    errors.sort_by_key(|e| e.index);
    Ok(ItemSubtitles { documents, errors })
}
