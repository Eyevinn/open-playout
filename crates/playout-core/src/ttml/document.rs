//! A parsed TTML document, prepared once for cheap re-timing and splitting.
//!
//! Everything that does not depend on the item or the output interval is worked out here, in
//! one linear pass over the XML tree:
//!
//! * the natural active interval of every kept body element (object time, exact ns, checked);
//! * which text runs are blank, with XML whitespace collapsed outside `xml:space="preserve"`;
//! * which body nodes can ever produce output (subtrees without text under `body`/`div` and
//!   metadata/foreign elements are dropped), so a blank `<p>` costs nothing per interval;
//! * the serialised start tag of every kept element (escaped, timing attributes removed), so
//!   rendering a document is a sequence of string appends;
//! * an index of the `head` styles and regions with their references resolved to indices, so
//!   pruning per document is a walk over what is kept, never a fixpoint over the whole head.

use std::collections::HashMap;

use super::time::{parse_multiplier, parse_param, parse_time, TimeParams};
use super::xml::{self, Element, Node as XNode, NsId, Tree, NO_NS, XML_NS};
use super::{TtmlError, NS_TT, NS_TTP};

/// Kind of a kept body element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Body,
    Div,
    P,
    Span,
    Br,
    Set,
}

impl Kind {
    /// `body`, `div` and `p` are dropped from a document when nothing inside has text.
    pub(super) fn needs_text(self) -> bool {
        matches!(self, Kind::Body | Kind::Div | Kind::P)
    }

    /// Timed elements: their begin/end are change points.
    fn timed(self) -> bool {
        !matches!(self, Kind::Br)
    }

    fn block(self) -> bool {
        matches!(self, Kind::Body | Kind::Div)
    }
}

/// A kept body element.
#[derive(Debug, Clone)]
pub(super) struct BodyElement {
    pub kind: Kind,
    /// `xml:id` or the local name (diagnostics and tests).
    pub label: Box<str>,
    /// `<qname attr="v" ...` without the closing `>`; timing attributes removed.
    pub open: String,
    /// `</qname>`.
    pub close: String,
    /// Kept children in document order (indices into [`TtmlDocument::nodes`]).
    pub kids: Vec<usize>,
    /// Natural begin (object time, ns).
    pub begin: i64,
    /// Natural end (object time, ns); `None` = open.
    pub end: Option<i64>,
    /// Head style definitions referenced by `style` (indices into [`Head::defs`]).
    pub styles: Vec<u32>,
    /// Head region definitions referenced by `region`.
    pub regions: Vec<u32>,
}

/// A kept body node.
#[derive(Debug, Clone)]
pub(super) enum BodyNode {
    Element(BodyElement),
    /// Escaped text; `blank` if it is XML whitespace only (computed once, here).
    Text {
        esc: String,
        blank: bool,
    },
}

/// Kind of a head definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DefKind {
    Style,
    Region,
    /// Any other child of `styling`/`layout`; always kept.
    Other,
}

/// A child of `styling` or `layout`, serialised once.
#[derive(Debug, Clone)]
pub(super) struct Def {
    pub kind: DefKind,
    pub xml: String,
    /// Style definitions this one refers to (its own `style`, and for a region the `style`
    /// attributes of its nested inline styles).
    pub edges: Vec<u32>,
}

/// A `styling` or `layout` group; its definitions are `defs[first..end]`.
#[derive(Debug, Clone)]
pub(super) struct Group {
    pub open: String,
    pub close: String,
    pub first: u32,
    pub end: u32,
}

/// The `head`, indexed once per document. Other head content (metadata, profiles, foreign
/// elements) has no effect on presentation and is not carried into the split documents.
#[derive(Debug, Clone)]
pub(super) struct Head {
    pub open: String,
    pub close: String,
    pub groups: Vec<Group>,
    pub defs: Vec<Def>,
    /// Every region definition (kept when the content refers to no region at all).
    pub regions: Vec<u32>,
    /// `Other` definitions (always kept).
    pub always: Vec<u32>,
}

/// A parsed TTML document (`ttp:timeBase="media"`, `par` time containers).
#[derive(Debug, Clone)]
pub struct TtmlDocument {
    params: TimeParams,
    /// `<qname attrs` of the root (no `>`).
    pub(super) root_open: String,
    pub(super) root_close: String,
    pub(super) head: Option<Head>,
    pub(super) nodes: Vec<BodyNode>,
    pub(super) body: Option<usize>,
}

/// Namespace ids the TTML layer needs, resolved once per document.
struct Names {
    tt: Option<NsId>,
    ttp: Option<NsId>,
}

impl Names {
    fn is_tt(&self, e: &Element, local: &str) -> bool {
        self.tt == Some(e.ns) && e.local() == local
    }
}

const TIMING_ATTRS: [&str; 4] = ["begin", "end", "dur", "timeContainer"];

fn is_xml_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// Serialise a start tag without `>`, skipping unprefixed timing attributes when `strip`.
fn open_tag(e: &Element, strip: bool) -> String {
    let mut s = String::with_capacity(e.qname.len() + 1 + e.attrs.len() * 16);
    s.push('<');
    s.push_str(&e.qname);
    for a in &e.attrs {
        if strip && a.ns == NO_NS && TIMING_ATTRS.contains(&a.local()) {
            continue;
        }
        s.push(' ');
        s.push_str(&a.qname);
        s.push_str("=\"");
        xml::escape_attr(&a.value, &mut s);
        s.push('"');
    }
    s
}

fn close_tag(e: &Element) -> String {
    format!("</{}>", e.qname)
}

/// `xml:space` in effect for `e`, given the parent's.
fn preserve(e: &Element, parent: bool) -> bool {
    match e.attr(XML_NS, "space").map(str::trim) {
        Some("preserve") => true,
        Some("default") => false,
        _ => parent,
    }
}

/// Escaped text: runs of XML whitespace collapse to one space unless `preserve` (equivalent
/// under TTML `xml:space="default"` presentation semantics, and bounds blank runs).
fn text_node(t: &str, blank: bool, preserve: bool) -> BodyNode {
    let mut esc = String::with_capacity(t.len().min(1024));
    if preserve {
        xml::escape_text(t, &mut esc);
    } else {
        let mut collapsed = String::with_capacity(t.len().min(1024));
        let mut ws = false;
        for c in t.chars() {
            if is_xml_ws(c) {
                if !ws {
                    collapsed.push(' ');
                }
                ws = true;
            } else {
                collapsed.push(c);
                ws = false;
            }
        }
        xml::escape_text(&collapsed, &mut esc);
    }
    BodyNode::Text { esc, blank }
}

impl TtmlDocument {
    /// Parse and prepare a TTML document. Errors on malformed XML, a root that is not
    /// `{http://www.w3.org/ns/ttml}tt`, a time base other than `media`, `timeContainer="seq"`,
    /// bad `ttp:*` parameters, more than one `head` or `body`, or a bad time expression.
    pub fn parse(input: &str) -> Result<Self, TtmlError> {
        let tree = xml::parse(input)?;
        let names = Names {
            tt: tree.ns_id(NS_TT),
            ttp: tree.ns_id(NS_TTP),
        };
        let root = tree
            .element(tree.root)
            .ok_or_else(|| TtmlError::NotTtml("no root element".into()))?;
        if !names.is_tt(root, "tt") {
            return Err(TtmlError::NotTtml(format!(
                "root element is {{{}}}{}, expected {{{NS_TT}}}tt",
                tree.ns_uri(root.ns).chars().take(64).collect::<String>(),
                root.local().chars().take(64).collect::<String>()
            )));
        }
        let params = read_params(root, &names)?;
        let mut head_el = None;
        let mut body_el = None;
        for &c in &root.children {
            let Some(e) = tree.element(c) else { continue };
            for (name, slot) in [("head", &mut head_el), ("body", &mut body_el)] {
                if names.is_tt(e, name) {
                    if slot.is_some() {
                        return Err(TtmlError::NotTtml(format!("more than one <{name}>")));
                    }
                    *slot = Some(c);
                }
            }
        }
        let root_preserve = preserve(root, false);
        let (head, style_ids, region_ids) = match head_el {
            Some(h) => {
                let (head, s, r) = build_head(&tree, &names, h);
                (Some(head), s, r)
            }
            None => (None, HashMap::new(), HashMap::new()),
        };
        let mut b = BodyBuilder {
            tree: &tree,
            names: &names,
            params: &params,
            style_ids: &style_ids,
            region_ids: &region_ids,
            nodes: Vec::new(),
        };
        let body = match body_el {
            Some(x) => b.build(x, None, 0, None, root_preserve)?.map(|(i, _)| i),
            None => None,
        };
        Ok(TtmlDocument {
            params,
            root_open: open_tag(root, false),
            root_close: close_tag(root),
            head,
            nodes: b.nodes,
            body,
        })
    }

    /// Timing parameters read from the root element.
    pub fn params(&self) -> &TimeParams {
        &self.params
    }

    /// Natural active intervals (object time) of the kept body elements in document order:
    /// `(xml:id or local name, begin_ns, end_ns)`; `None` = open end. Elements that can never
    /// show text (and metadata or foreign elements) are not kept.
    pub fn intervals(&self) -> Vec<(String, i64, Option<i64>)> {
        let mut v = Vec::new();
        let mut stack: Vec<usize> = self.body.into_iter().collect();
        while let Some(i) = stack.pop() {
            if let Some(BodyNode::Element(e)) = self.nodes.get(i) {
                v.push((e.label.to_string(), e.begin, e.end));
                stack.extend(e.kids.iter().rev());
            }
        }
        v
    }

    pub(super) fn element(&self, i: usize) -> Option<&BodyElement> {
        match self.nodes.get(i) {
            Some(BodyNode::Element(e)) => Some(e),
            _ => None,
        }
    }
}

fn read_params(root: &Element, names: &Names) -> Result<TimeParams, TtmlError> {
    let mut params = TimeParams::default();
    let Some(ttp) = names.ttp else {
        return Ok(params);
    };
    if let Some(tb) = root.attr(ttp, "timeBase") {
        if tb.trim() != "media" {
            return Err(TtmlError::Unsupported(format!(
                "ttp:timeBase {:?} (only \"media\")",
                tb.chars().take(32).collect::<String>()
            )));
        }
    }
    if let Some(v) = root.attr(ttp, "frameRate") {
        params.frame_rate = parse_param("ttp:frameRate", v)?;
        params.frame_rate_given = true;
    }
    if let Some(v) = root.attr(ttp, "frameRateMultiplier") {
        params.frame_rate_multiplier = parse_multiplier(v)?;
    }
    if let Some(v) = root.attr(ttp, "subFrameRate") {
        params.sub_frame_rate = parse_param("ttp:subFrameRate", v)?;
    }
    if let Some(v) = root.attr(ttp, "tickRate") {
        params.tick_rate = Some(parse_param("ttp:tickRate", v)?);
    }
    Ok(params)
}

/// Serialise a head subtree: blank text dropped, timing removed from `region`/`set` (the
/// split documents have their own timing; EBU-TT-D and IMSC1 Text do not time regions).
fn write_head_subtree(tree: &Tree, names: &Names, i: usize, out: &mut String) {
    match tree.nodes.get(i) {
        Some(XNode::Element(e)) => {
            let strip = names.tt == Some(e.ns) && matches!(e.local(), "region" | "set");
            out.push_str(&open_tag(e, strip));
            let kept: Vec<usize> = e
                .children
                .iter()
                .copied()
                .filter(|&c| !matches!(tree.nodes.get(c), Some(XNode::Text(t)) if t.chars().all(is_xml_ws)))
                .collect();
            if kept.is_empty() {
                out.push_str("/>");
                return;
            }
            out.push('>');
            for c in kept {
                write_head_subtree(tree, names, c, out);
            }
            out.push_str(&close_tag(e));
        }
        Some(XNode::Text(t)) => xml::escape_text(t, out),
        None => {}
    }
}

/// `style` IDREFS of TTML elements in the subtree of `i`.
fn collect_style_refs<'t>(tree: &'t Tree, names: &Names, i: usize, out: &mut Vec<&'t str>) {
    if let Some(e) = tree.element(i) {
        if names.tt == Some(e.ns) {
            if let Some(v) = e.attr(NO_NS, "style") {
                out.extend(v.split_ascii_whitespace());
            }
        }
        for &c in &e.children {
            collect_style_refs(tree, names, c, out);
        }
    }
}

type IdMap = HashMap<String, u32>;

fn build_head(tree: &Tree, names: &Names, h: usize) -> (Head, IdMap, IdMap) {
    let mut head = Head {
        open: String::new(),
        close: String::new(),
        groups: Vec::new(),
        defs: Vec::new(),
        regions: Vec::new(),
        always: Vec::new(),
    };
    let mut style_ids = IdMap::new();
    let mut region_ids = IdMap::new();
    // (def index, xml node) for resolving references once all ids are known.
    let mut sources: Vec<(usize, usize)> = Vec::new();
    let Some(he) = tree.element(h) else {
        return (head, style_ids, region_ids);
    };
    head.open = open_tag(he, false);
    head.close = close_tag(he);
    for &g in &he.children {
        let Some(ge) = tree.element(g) else { continue };
        if !(names.is_tt(ge, "styling") || names.is_tt(ge, "layout")) {
            continue;
        }
        let first = head.defs.len() as u32;
        for &c in &ge.children {
            let Some(ce) = tree.element(c) else { continue };
            let id = ce.attr(XML_NS, "id");
            let kind = if names.is_tt(ce, "style") {
                // A style without xml:id cannot be referenced.
                let Some(id) = id else { continue };
                if style_ids.contains_key(id) {
                    continue; // duplicate id: the first definition wins
                }
                style_ids.insert(id.to_string(), head.defs.len() as u32);
                DefKind::Style
            } else if names.is_tt(ce, "region") {
                if let Some(id) = id {
                    if region_ids.contains_key(id) {
                        continue;
                    }
                    region_ids.insert(id.to_string(), head.defs.len() as u32);
                }
                head.regions.push(head.defs.len() as u32);
                DefKind::Region
            } else {
                head.always.push(head.defs.len() as u32);
                DefKind::Other
            };
            let mut s = String::new();
            write_head_subtree(tree, names, c, &mut s);
            sources.push((head.defs.len(), c));
            head.defs.push(Def {
                kind,
                xml: s,
                edges: Vec::new(),
            });
        }
        head.groups.push(Group {
            open: open_tag(ge, false),
            close: close_tag(ge),
            first,
            end: head.defs.len() as u32,
        });
    }
    let mut refs = Vec::new();
    for (d, x) in sources {
        let Some(def) = head.defs.get_mut(d) else {
            continue;
        };
        if def.kind == DefKind::Other {
            continue;
        }
        refs.clear();
        collect_style_refs(tree, names, x, &mut refs);
        def.edges = refs
            .iter()
            .filter_map(|r| style_ids.get(*r).copied())
            .collect();
    }
    (head, style_ids, region_ids)
}

struct BodyBuilder<'t> {
    tree: &'t Tree,
    names: &'t Names,
    params: &'t TimeParams,
    style_ids: &'t IdMap,
    region_ids: &'t IdMap,
    nodes: Vec<BodyNode>,
}

fn kind_of(names: &Names, e: &Element) -> Option<Kind> {
    if names.tt != Some(e.ns) {
        return None;
    }
    Some(match e.local() {
        "body" => Kind::Body,
        "div" => Kind::Div,
        "p" => Kind::P,
        "span" => Kind::Span,
        "br" => Kind::Br,
        "set" => Kind::Set,
        _ => return None,
    })
}

fn resolve(ids: &IdMap, v: Option<&str>) -> Vec<u32> {
    v.map(|v| {
        v.split_ascii_whitespace()
            .filter_map(|r| ids.get(r).copied())
            .collect()
    })
    .unwrap_or_default()
}

impl BodyBuilder<'_> {
    /// Build the kept subtree of `x`. `parent` is the parent's kind (`None` for `body`).
    /// Returns the node index and whether the subtree has non-blank text, or `None` when the
    /// element can never produce output. Recursion depth is bounded by [`xml::MAX_DEPTH`].
    fn build(
        &mut self,
        x: usize,
        parent: Option<Kind>,
        pb: i64,
        pe: Option<i64>,
        parent_preserve: bool,
    ) -> Result<Option<(usize, bool)>, TtmlError> {
        let Some(e) = self.tree.element(x) else {
            return Ok(None);
        };
        // Foreign elements, metadata and other TTML elements in content are not presented.
        let Some(kind) = kind_of(self.names, e) else {
            return Ok(None);
        };
        let (begin, end) = element_interval(e, kind, pb, pe, self.params)?;
        let keep_here = match parent {
            None => kind == Kind::Body,
            Some(pk) if pk.block() => matches!(kind, Kind::Div | Kind::P | Kind::Set),
            Some(Kind::P | Kind::Span) => matches!(kind, Kind::Span | Kind::Br | Kind::Set),
            Some(_) => false,
        };
        if !keep_here {
            // Still validate timing below, so errors do not depend on content.
            self.validate_subtree(e, begin, end)?;
            return Ok(None);
        }
        let preserve = preserve(e, parent_preserve);
        let mut kids = Vec::new();
        let mut has_text = false;
        if !matches!(kind, Kind::Br | Kind::Set) {
            for &c in &e.children {
                match self.tree.nodes.get(c) {
                    Some(XNode::Text(t)) => {
                        let blank = t.chars().all(is_xml_ws);
                        if kind.block() && blank {
                            continue; // formatting between block children
                        }
                        has_text |= !blank;
                        let n = text_node(t, blank, preserve);
                        kids.push(self.push(n));
                    }
                    Some(XNode::Element(_)) => {
                        if let Some((k, t)) = self.build(c, Some(kind), begin, end, preserve)? {
                            has_text |= t;
                            kids.push(k);
                        }
                    }
                    None => {}
                }
            }
        }
        // Blocks and paragraphs without any text can never be shown.
        if kind.needs_text() && kind != Kind::Body && !has_text {
            return Ok(None);
        }
        let label = e
            .attr(XML_NS, "id")
            .unwrap_or_else(|| e.local())
            .chars()
            .take(64)
            .collect::<String>()
            .into_boxed_str();
        let el = BodyElement {
            kind,
            label,
            open: open_tag(e, true),
            close: close_tag(e),
            kids,
            begin,
            end,
            styles: resolve(self.style_ids, e.attr(NO_NS, "style")),
            regions: resolve(self.region_ids, e.attr(NO_NS, "region")),
        };
        Ok(Some((self.push(BodyNode::Element(el)), has_text)))
    }

    fn push(&mut self, n: BodyNode) -> usize {
        self.nodes.push(n);
        self.nodes.len() - 1
    }

    /// Validate the timing of TTML timed elements in a dropped subtree.
    fn validate_subtree(&self, e: &Element, begin: i64, end: Option<i64>) -> Result<(), TtmlError> {
        for &c in &e.children {
            let Some(ce) = self.tree.element(c) else {
                continue;
            };
            let Some(ck) = kind_of(self.names, ce) else {
                continue;
            };
            let (b, en) = element_interval(ce, ck, begin, end, self.params)?;
            self.validate_subtree(ce, b, en)?;
        }
        Ok(())
    }
}

/// TTML1 §10.4 (par containers only): `begin`/`end` are offsets from the parent's begin,
/// `dur` from the element's own begin; without `end`/`dur` an element lasts as long as its
/// parent; every interval is clipped to the parent's. All sums are checked.
fn element_interval(
    el: &Element,
    kind: Kind,
    pb: i64,
    pe: Option<i64>,
    p: &TimeParams,
) -> Result<(i64, Option<i64>), TtmlError> {
    if !kind.timed() {
        return Ok((pb, pe));
    }
    match el.attr(NO_NS, "timeContainer").map(str::trim) {
        None | Some("par") => {}
        Some("seq") => {
            return Err(TtmlError::Unsupported(
                "timeContainer=\"seq\" (only par)".into(),
            ))
        }
        Some(other) => {
            return Err(TtmlError::NotTtml(format!(
                "invalid timeContainer {:?}",
                other.chars().take(32).collect::<String>()
            )))
        }
    }
    let overflow = |what: &str| TtmlError::Time {
        expr: what.to_string(),
        reason: "time overflows".into(),
    };
    let begin = el
        .attr(NO_NS, "begin")
        .map(|v| parse_time(v, p))
        .transpose()?;
    let end = el
        .attr(NO_NS, "end")
        .map(|v| parse_time(v, p))
        .transpose()?;
    let dur = el
        .attr(NO_NS, "dur")
        .map(|v| parse_time(v, p))
        .transpose()?;
    let b = pb
        .checked_add(begin.unwrap_or(0))
        .ok_or_else(|| overflow("begin"))?;
    let end_abs = end
        .map(|x| pb.checked_add(x).ok_or_else(|| overflow("end")))
        .transpose()?;
    let dur_abs = dur
        .map(|d| b.checked_add(d).ok_or_else(|| overflow("dur")))
        .transpose()?;
    let mut e = match (end_abs, dur_abs) {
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
