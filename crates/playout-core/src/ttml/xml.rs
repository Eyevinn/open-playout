//! A small, strict XML reader for the TTML subset (issue #37).
//!
//! Supported: the XML declaration and processing instructions (skipped), comments (skipped),
//! elements with single- or double-quoted attributes, character data, CDATA sections, the five
//! predefined entities, numeric character references, and namespace resolution (`xmlns`,
//! `xmlns:p`, the implicit `xml` prefix).
//!
//! Rejected with an error: `<!DOCTYPE` and every other markup declaration (so there is no
//! entity expansion at all), unknown entities, undeclared prefixes, mismatched or unclosed tags,
//! duplicate attributes, `--` inside a comment, text outside the root element, and inputs over
//! the size, depth, node, attribute or namespace limits below.
//!
//! The tree is an arena (`Vec<Node>`, children as indices) and namespace URIs are interned, so
//! memory is linear in the input: no per-element copy of a namespace URI. The reader is
//! iterative and never panics: it only slices the input at ASCII delimiters, which are always
//! UTF-8 character boundaries, and every index is checked.
//!
//! Cost: one pass over the input. Per element, attribute duplicate checks are quadratic in the
//! attribute count (at most [`MAX_ATTRS`]) and prefix lookups scan the in-scope bindings (at
//! most [`MAX_NS_IN_SCOPE`]), so the total is linear in the input with a small constant.

use std::collections::HashMap;

use super::TtmlError;

/// XML namespace bound to the `xml` prefix.
pub const NS_XML: &str = "http://www.w3.org/XML/1998/namespace";
/// Namespace of `xmlns` / `xmlns:*` attributes.
pub const NS_XMLNS: &str = "http://www.w3.org/2000/xmlns/";

/// Largest accepted input (bytes). Matches the `tams-client` object cap.
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
/// Deepest accepted element nesting.
pub const MAX_DEPTH: usize = 64;
/// Most nodes (elements and text runs) in one document.
pub const MAX_NODES: usize = 100_000;
/// Most attributes on one element.
pub const MAX_ATTRS: usize = 64;
/// Most namespace bindings in scope at any point (a TTML document declares about ten).
pub const MAX_NS_IN_SCOPE: usize = 32;

/// Interned namespace URI. [`NO_NS`] is "no namespace".
pub type NsId = u32;
/// No namespace (unprefixed attributes, elements without a default namespace).
pub const NO_NS: NsId = 0;
/// [`NS_XML`].
pub const XML_NS: NsId = 1;
/// [`NS_XMLNS`].
pub const XMLNS_NS: NsId = 2;

/// An attribute with its resolved namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    /// Name as written, e.g. `ttp:frameRate`.
    pub qname: String,
    /// Resolved namespace ([`NO_NS`] when unprefixed).
    pub ns: NsId,
    /// Byte offset of the local part in `qname`.
    local_at: usize,
    /// Value after entity expansion and attribute-value normalisation.
    pub value: String,
}

impl Attr {
    /// Local part of the name.
    pub fn local(&self) -> &str {
        self.qname.get(self.local_at..).unwrap_or("")
    }
}

/// An element with its resolved namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Name as written, e.g. `tt:p` or `p`.
    pub qname: String,
    /// Resolved namespace.
    pub ns: NsId,
    /// Byte offset of the local part in `qname`.
    local_at: usize,
    /// Attributes in document order (namespace declarations included).
    pub attrs: Vec<Attr>,
    /// Child node indices in document order.
    pub children: Vec<usize>,
}

impl Element {
    /// Local part of the name.
    pub fn local(&self) -> &str {
        self.qname.get(self.local_at..).unwrap_or("")
    }

    /// Value of the attribute `{ns}local`.
    pub fn attr(&self, ns: NsId, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.ns == ns && a.local() == local)
            .map(|a| a.value.as_str())
    }
}

/// A node of the arena.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    /// An element.
    Element(Element),
    /// Character data (entities resolved, CDATA merged in, line ends normalised to LF).
    Text(String),
}

/// A parsed document.
#[derive(Debug, Clone)]
pub struct Tree {
    /// All nodes; the root element is [`Tree::root`].
    pub nodes: Vec<Node>,
    /// Index of the root element.
    pub root: usize,
    namespaces: Vec<String>,
    ns_index: HashMap<String, NsId>,
}

impl Tree {
    /// The element at `i`, if `i` is an element.
    pub fn element(&self, i: usize) -> Option<&Element> {
        match self.nodes.get(i) {
            Some(Node::Element(e)) => Some(e),
            _ => None,
        }
    }

    /// The id of a namespace URI, if the document uses it.
    pub fn ns_id(&self, uri: &str) -> Option<NsId> {
        self.ns_index.get(uri).copied()
    }

    /// The URI of a namespace id (`""` for [`NO_NS`] or an unknown id).
    pub fn ns_uri(&self, id: NsId) -> &str {
        self.namespaces
            .get(id as usize)
            .map(String::as_str)
            .unwrap_or("")
    }
}

/// Append character data, escaped for element content.
pub fn escape_text(s: &str, out: &mut String) {
    escape_into(s, false, out)
}

/// Append an attribute value, escaped for a double-quoted attribute.
pub fn escape_attr(s: &str, out: &mut String) {
    escape_into(s, true, out)
}

fn escape_into(s: &str, attr: bool, out: &mut String) {
    let mut last = 0;
    for (i, c) in s.char_indices() {
        let rep = match c {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' if attr => "&quot;",
            '\t' if attr => "&#x9;",
            '\n' if attr => "&#xA;",
            '\r' => "&#xD;",
            _ => continue,
        };
        out.push_str(s.get(last..i).unwrap_or(""));
        out.push_str(rep);
        last = i + c.len_utf8();
    }
    out.push_str(s.get(last..).unwrap_or(""));
}

fn err(offset: usize, reason: impl Into<String>) -> TtmlError {
    TtmlError::Xml {
        offset,
        reason: reason.into(),
    }
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

/// Whether `c` is an XML 1.0 `Char`.
fn is_xml_char(c: char) -> bool {
    !((c < ' ' && !matches!(c, '\t' | '\n' | '\r')) || c == '\u{fffe}' || c == '\u{ffff}')
}

/// An open element on the parser stack.
struct Open {
    node: usize,
    /// Namespace bindings this element pushed onto the scope.
    bindings: usize,
    /// Byte offset of the start tag.
    at: usize,
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    pos: usize,
    nodes: Vec<Node>,
    /// `(prefix, namespace)`; `""` is the default namespace.
    scope: Vec<(&'a str, NsId)>,
    namespaces: Vec<String>,
    ns_index: HashMap<String, NsId>,
}

/// Parse a complete XML document.
pub fn parse(input: &str) -> Result<Tree, TtmlError> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(TtmlError::TooLarge {
            bytes: input.len(),
            max: MAX_INPUT_BYTES,
        });
    }
    let s = input.strip_prefix('\u{feff}').unwrap_or(input);
    if let Some(i) = s.find(|c: char| !is_xml_char(c)) {
        return Err(err(i, "character not allowed in XML"));
    }
    let mut p = Parser {
        s,
        b: s.as_bytes(),
        pos: 0,
        nodes: Vec::new(),
        scope: Vec::new(),
        namespaces: Vec::new(),
        ns_index: HashMap::new(),
    };
    for uri in ["", NS_XML, NS_XMLNS] {
        p.intern(uri);
    }
    let root = p.run()?;
    Ok(Tree {
        nodes: p.nodes,
        root,
        namespaces: p.namespaces,
        ns_index: p.ns_index,
    })
}

impl<'a> Parser<'a> {
    fn intern(&mut self, uri: &str) -> NsId {
        if let Some(&id) = self.ns_index.get(uri) {
            return id;
        }
        let id = self.namespaces.len() as NsId;
        self.namespaces.push(uri.to_string());
        self.ns_index.insert(uri.to_string(), id);
        id
    }

    fn starts(&self, pat: &str) -> bool {
        self.b
            .get(self.pos..)
            .is_some_and(|r| r.starts_with(pat.as_bytes()))
    }

    /// Byte offset of `pat` at or after `from` (linear scan).
    fn find(&self, from: usize, pat: &str) -> Option<usize> {
        let pat = pat.as_bytes();
        let first = *pat.first()?;
        let hay = self.b.get(from..)?;
        let mut i = 0;
        while i < hay.len() {
            let j = hay.get(i..)?.iter().position(|&c| c == first)? + i;
            if hay.get(j..)?.starts_with(pat) {
                return Some(from + j);
            }
            i = j + 1;
        }
        None
    }

    fn byte(&self, at: usize) -> Option<u8> {
        self.b.get(at).copied()
    }

    fn skip_ws(&mut self) {
        while self.byte(self.pos).is_some_and(is_ws) {
            self.pos += 1;
        }
    }

    fn slice(&self, from: usize, to: usize) -> &'a str {
        self.s.get(from..to).unwrap_or("")
    }

    fn push_node(&mut self, n: Node) -> Result<usize, TtmlError> {
        if self.nodes.len() >= MAX_NODES {
            return Err(err(self.pos, format!("more than {MAX_NODES} nodes")));
        }
        self.nodes.push(n);
        Ok(self.nodes.len() - 1)
    }

    fn add_child(&mut self, parent: usize, child: usize) {
        if let Some(Node::Element(e)) = self.nodes.get_mut(parent) {
            e.children.push(child);
        }
    }

    fn flush_text(&mut self, text: &mut String, parent: Option<usize>) -> Result<(), TtmlError> {
        if text.is_empty() {
            return Ok(());
        }
        let Some(parent) = parent else {
            text.clear();
            return Ok(());
        };
        let id = self.push_node(Node::Text(std::mem::take(text)))?;
        self.add_child(parent, id);
        Ok(())
    }

    fn name(&mut self) -> Result<&'a str, TtmlError> {
        let start = self.pos;
        while let Some(c) = self.byte(self.pos) {
            if is_ws(c) || matches!(c, b'/' | b'>' | b'=' | b'<' | b'"' | b'\'' | b'&' | b'?') {
                break;
            }
            self.pos += 1;
        }
        let n = self.slice(start, self.pos);
        let first = n.as_bytes().first().copied().unwrap_or(b'0');
        let ok = !n.is_empty()
            && !n.starts_with(':')
            && !n.ends_with(':')
            && n.bytes().filter(|&c| c == b':').count() <= 1
            && !first.is_ascii_digit()
            && !matches!(first, b'-' | b'.')
            && !n.contains(|c: char| {
                c.is_ascii_punctuation() && !matches!(c, ':' | '_' | '-' | '.')
            });
        if !ok {
            return Err(err(start, format!("invalid name {:?}", trunc(n))));
        }
        Ok(n)
    }

    fn resolve(&self, prefix: &str, at: usize) -> Result<NsId, TtmlError> {
        if prefix == "xml" {
            return Ok(XML_NS);
        }
        match self.scope.iter().rev().find(|(p, _)| *p == prefix) {
            Some(&(_, ns)) => Ok(ns),
            None if prefix.is_empty() => Ok(NO_NS),
            None => Err(err(
                at,
                format!("undeclared namespace prefix {:?}", trunc(prefix)),
            )),
        }
    }

    fn pop_scope(&mut self, n: usize) {
        let len = self.scope.len();
        self.scope.truncate(len.saturating_sub(n));
    }

    fn run(&mut self) -> Result<usize, TtmlError> {
        let mut stack: Vec<Open> = Vec::new();
        let mut root: Option<usize> = None;
        let mut text = String::new();
        while self.pos < self.b.len() {
            if self.byte(self.pos) != Some(b'<') {
                let end = self.find(self.pos, "<").unwrap_or(self.b.len());
                let raw = self.slice(self.pos, end);
                if stack.is_empty() {
                    if !raw.bytes().all(is_ws) {
                        return Err(err(self.pos, "text outside the root element"));
                    }
                } else {
                    if raw.contains("]]>") {
                        return Err(err(self.pos, "']]>' in character data"));
                    }
                    unescape_into(raw, self.pos, false, &mut text)?;
                }
                self.pos = end;
                continue;
            }
            if self.starts("<?") {
                let at = self.pos;
                self.pos += 2;
                let target = self.name()?;
                if target.eq_ignore_ascii_case("xml") && at != 0 {
                    return Err(err(at, "XML declaration not at the start"));
                }
                let end = self
                    .find(self.pos, "?>")
                    .ok_or_else(|| err(at, "unterminated processing instruction"))?;
                self.pos = end + 2;
            } else if self.starts("<!--") {
                let at = self.pos;
                let dashes = self
                    .find(self.pos + 4, "--")
                    .ok_or_else(|| err(at, "unterminated comment"))?;
                if self.byte(dashes + 2) != Some(b'>') {
                    return Err(err(dashes, "'--' inside a comment"));
                }
                self.pos = dashes + 3;
            } else if self.starts("<![CDATA[") {
                if stack.is_empty() {
                    return Err(err(self.pos, "CDATA outside the root element"));
                }
                let start = self.pos + 9;
                let end = self
                    .find(start, "]]>")
                    .ok_or_else(|| err(self.pos, "unterminated CDATA section"))?;
                normalise_newlines_into(self.slice(start, end), &mut text);
                self.pos = end + 3;
            } else if self.starts("<!") {
                return Err(err(
                    self.pos,
                    "DOCTYPE and markup declarations are not accepted",
                ));
            } else if self.starts("</") {
                let at = self.pos;
                self.pos += 2;
                let name = self.name()?;
                self.skip_ws();
                if self.byte(self.pos) != Some(b'>') {
                    return Err(err(self.pos, "expected '>' in end tag"));
                }
                self.pos += 1;
                let open = stack
                    .pop()
                    .ok_or_else(|| err(at, format!("unexpected end tag </{}>", trunc(name))))?;
                let qname = match self.nodes.get(open.node) {
                    Some(Node::Element(e)) => e.qname.as_str(),
                    _ => "",
                };
                if qname != name {
                    return Err(err(
                        at,
                        format!(
                            "end tag </{}> does not match <{}>",
                            trunc(name),
                            trunc(qname)
                        ),
                    ));
                }
                self.flush_text(&mut text, Some(open.node))?;
                self.pop_scope(open.bindings);
                if stack.is_empty() {
                    root = Some(open.node);
                }
            } else {
                if root.is_some() && stack.is_empty() {
                    return Err(err(self.pos, "more than one root element"));
                }
                let parent = stack.last().map(|o| o.node);
                self.flush_text(&mut text, parent)?;
                let (open, empty) = self.start_tag()?;
                if let Some(parent) = parent {
                    self.add_child(parent, open.node);
                }
                if empty {
                    self.pop_scope(open.bindings);
                    if stack.is_empty() {
                        root = Some(open.node);
                    }
                } else {
                    if stack.len() >= MAX_DEPTH {
                        return Err(err(open.at, format!("nesting deeper than {MAX_DEPTH}")));
                    }
                    stack.push(open);
                }
            }
        }
        if let Some(open) = stack.last() {
            return Err(err(open.at, "unclosed element"));
        }
        root.ok_or_else(|| err(self.pos, "no root element"))
    }

    /// Parse `<name attr="v" ...>` or `.../>` starting at `<`. Adds the element to the arena,
    /// pushes its namespace bindings and returns it with whether it was self-closing.
    fn start_tag(&mut self) -> Result<(Open, bool), TtmlError> {
        let at = self.pos;
        self.pos += 1;
        let qname = self.name()?;
        let mut raw: Vec<(&'a str, String, usize)> = Vec::new();
        let empty;
        loop {
            let had_ws = self.byte(self.pos).is_some_and(is_ws);
            self.skip_ws();
            match self.byte(self.pos) {
                None => return Err(err(at, "unterminated start tag")),
                Some(b'>') => {
                    self.pos += 1;
                    empty = false;
                    break;
                }
                Some(b'/') => {
                    if self.byte(self.pos + 1) != Some(b'>') {
                        return Err(err(self.pos, "expected '/>'"));
                    }
                    self.pos += 2;
                    empty = true;
                    break;
                }
                Some(_) => {
                    if !had_ws {
                        return Err(err(self.pos, "expected whitespace before attribute"));
                    }
                    let a_at = self.pos;
                    let an = self.name()?;
                    self.skip_ws();
                    if self.byte(self.pos) != Some(b'=') {
                        return Err(err(self.pos, "expected '=' after attribute name"));
                    }
                    self.pos += 1;
                    self.skip_ws();
                    let q = match self.byte(self.pos) {
                        Some(q @ (b'"' | b'\'')) => q,
                        _ => return Err(err(self.pos, "expected quoted attribute value")),
                    };
                    let vstart = self.pos + 1;
                    let vend = self
                        .b
                        .get(vstart..)
                        .and_then(|r| r.iter().position(|&c| c == q))
                        .map(|i| vstart + i)
                        .ok_or_else(|| err(a_at, "unterminated attribute value"))?;
                    let rawv = self.slice(vstart, vend);
                    if rawv.contains('<') {
                        return Err(err(vstart, "'<' in attribute value"));
                    }
                    let mut v = String::with_capacity(rawv.len());
                    unescape_into(rawv, vstart, true, &mut v)?;
                    self.pos = vend + 1;
                    if raw.len() >= MAX_ATTRS {
                        return Err(err(a_at, format!("more than {MAX_ATTRS} attributes")));
                    }
                    if raw.iter().any(|(n, _, _)| *n == an) {
                        return Err(err(a_at, format!("duplicate attribute {}", trunc(an))));
                    }
                    raw.push((an, v, a_at));
                }
            }
        }
        // Namespace declarations first, then resolve names.
        let mut bindings = 0;
        let mut declared: Vec<(&'a str, NsId)> = Vec::new();
        for (n, v, a_at) in &raw {
            let prefix = if *n == "xmlns" {
                Some("")
            } else {
                n.strip_prefix("xmlns:")
            };
            let Some(prefix) = prefix else { continue };
            if prefix == "xmlns" || v == NS_XMLNS {
                return Err(err(*a_at, "the xmlns prefix and namespace are reserved"));
            }
            if prefix == "xml" || v == NS_XML {
                if prefix == "xml" && v == NS_XML {
                    continue; // allowed, and already implicit
                }
                return Err(err(*a_at, "the xml prefix and namespace are reserved"));
            }
            if !prefix.is_empty() && v.is_empty() {
                return Err(err(*a_at, "empty namespace for a prefix"));
            }
            let id = self.intern(v);
            declared.push((prefix, id));
        }
        for d in declared {
            if self.scope.len() >= MAX_NS_IN_SCOPE {
                self.pop_scope(bindings);
                return Err(err(
                    at,
                    format!("more than {MAX_NS_IN_SCOPE} namespace bindings in scope"),
                ));
            }
            self.scope.push(d);
            bindings += 1;
        }
        let result = self.build_element(at, qname, raw);
        match result {
            Ok(el) => {
                let node = self.push_node(Node::Element(el));
                match node {
                    Ok(node) => Ok((Open { node, bindings, at }, empty)),
                    Err(e) => {
                        self.pop_scope(bindings);
                        Err(e)
                    }
                }
            }
            Err(e) => {
                self.pop_scope(bindings);
                Err(e)
            }
        }
    }

    fn build_element(
        &self,
        at: usize,
        qname: &'a str,
        raw: Vec<(&'a str, String, usize)>,
    ) -> Result<Element, TtmlError> {
        let (prefix, local_at) = split_qname(qname);
        let ns = self.resolve(prefix, at)?;
        let mut attrs: Vec<Attr> = Vec::with_capacity(raw.len());
        for (n, value, a_at) in raw {
            let (p, l_at) = split_qname(n);
            let ans = if n == "xmlns" || p == "xmlns" {
                XMLNS_NS
            } else if p.is_empty() {
                NO_NS
            } else {
                self.resolve(p, a_at)?
            };
            let local = n.get(l_at..).unwrap_or("");
            if ans != NO_NS && attrs.iter().any(|a| a.ns == ans && a.local() == local) {
                return Err(err(a_at, format!("duplicate attribute {}", trunc(n))));
            }
            attrs.push(Attr {
                qname: n.to_string(),
                ns: ans,
                local_at: l_at,
                value,
            });
        }
        Ok(Element {
            qname: qname.to_string(),
            ns,
            local_at,
            attrs,
            children: Vec::new(),
        })
    }
}

/// `(prefix, byte offset of the local part)`.
fn split_qname(n: &str) -> (&str, usize) {
    match n.split_once(':') {
        Some((p, _)) => (p, p.len() + 1),
        None => ("", 0),
    }
}

/// At most 64 characters of `s`, for error messages.
fn trunc(s: &str) -> String {
    s.chars().take(64).collect()
}

/// Append `s` with CR LF and lone CR turned into LF (XML 1.0 §2.11).
fn normalise_newlines_into(s: &str, out: &mut String) {
    if !s.contains('\r') {
        out.push_str(s);
        return;
    }
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
}

/// Append a literal (non-reference) run: line ends normalised; in attribute values literal
/// tab, CR and LF become spaces (attribute-value normalisation, XML 1.0 §3.3.3).
fn push_literal(s: &str, attr: bool, out: &mut String) {
    if attr {
        if s.bytes().any(|c| matches!(c, b'\t' | b'\r' | b'\n')) {
            let mut n = String::with_capacity(s.len());
            normalise_newlines_into(s, &mut n);
            out.extend(
                n.chars()
                    .map(|c| if matches!(c, '\t' | '\n') { ' ' } else { c }),
            );
        } else {
            out.push_str(s);
        }
    } else {
        normalise_newlines_into(s, out);
    }
}

/// Append `raw` to `out`, resolving predefined entities and character references.
fn unescape_into(raw: &str, base: usize, attr: bool, out: &mut String) -> Result<(), TtmlError> {
    let mut rest = raw;
    let mut off = base;
    while let Some(i) = rest.find('&') {
        push_literal(rest.get(..i).unwrap_or(""), attr, out);
        let after = rest.get(i + 1..).unwrap_or("");
        // Look at most 12 bytes ahead, so a run of `&` without `;` stays linear.
        let window = &after.as_bytes()[..after.len().min(12)];
        let semi = window
            .iter()
            .position(|&c| c == b';')
            .ok_or_else(|| err(off + i, "unterminated entity reference"))?;
        let ent = after.get(..semi).unwrap_or("");
        let c = match ent {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "apos" => '\'',
            "quot" => '"',
            _ => {
                let code = if let Some(h) = ent.strip_prefix("#x") {
                    if h.is_empty() || !h.bytes().all(|c| c.is_ascii_hexdigit()) {
                        None
                    } else {
                        u32::from_str_radix(h, 16).ok()
                    }
                } else if let Some(d) = ent.strip_prefix('#') {
                    if d.is_empty() || !d.bytes().all(|c| c.is_ascii_digit()) {
                        None
                    } else {
                        d.parse::<u32>().ok()
                    }
                } else {
                    return Err(err(off + i, format!("unknown entity &{};", trunc(ent))));
                };
                code.and_then(char::from_u32)
                    .filter(|&c| c != '\0' && is_xml_char(c))
                    .ok_or_else(|| {
                        err(
                            off + i,
                            format!("invalid character reference &{};", trunc(ent)),
                        )
                    })?
            }
        };
        out.push(c);
        let consumed = i + 1 + semi + 1;
        rest = rest.get(consumed..).unwrap_or("");
        off += consumed;
    }
    push_literal(rest, attr, out);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(t: &Tree, i: usize) -> &Element {
        t.element(i).unwrap()
    }

    fn kids(t: &Tree, i: usize) -> Vec<usize> {
        el(t, i)
            .children
            .iter()
            .copied()
            .filter(|&c| t.element(c).is_some())
            .collect()
    }

    #[test]
    fn parses_namespaces_attributes_and_entities() {
        let t = parse(
            "\u{feff}<?xml version=\"1.0\"?><!-- c --><tt xmlns='http://www.w3.org/ns/ttml' \
             xmlns:ttp=\"http://www.w3.org/ns/ttml#parameter\" ttp:frameRate=\"25\" xml:lang=\"sv\">\
             <body><p a=\"x &amp; &#x3C;y&#62;\" b='1\t2&#10;3'>A &lt;b&gt; <![CDATA[<raw>]]> &#229;\r\nz</p></body></tt>",
        )
        .unwrap();
        let tt_ns = t.ns_id("http://www.w3.org/ns/ttml").unwrap();
        let ttp = t.ns_id("http://www.w3.org/ns/ttml#parameter").unwrap();
        let root = el(&t, t.root);
        assert_eq!((root.ns, root.local()), (tt_ns, "tt"));
        assert_eq!(root.attr(ttp, "frameRate"), Some("25"));
        assert_eq!(root.attr(XML_NS, "lang"), Some("sv"));
        let body = kids(&t, t.root)[0];
        assert_eq!(el(&t, body).local(), "body");
        let p = kids(&t, body)[0];
        assert_eq!(el(&t, p).attr(NO_NS, "a"), Some("x & <y>"));
        assert_eq!(el(&t, p).attr(NO_NS, "b"), Some("1 2\n3"));
        let text = el(&t, p).children[0];
        assert_eq!(t.nodes[text], Node::Text("A <b> <raw> å\nz".into()));
    }

    #[test]
    fn prefixed_elements_resolve_and_namespaces_are_interned() {
        let t = parse(r#"<tt:tt xmlns:tt="urn:t"><tt:p/><x:p xmlns:x="urn:t"/></tt:tt>"#).unwrap();
        let ns = t.ns_id("urn:t").unwrap();
        let k = kids(&t, t.root);
        assert!(k
            .iter()
            .all(|&c| el(&t, c).ns == ns && el(&t, c).local() == "p"));
        assert_eq!(t.ns_uri(ns), "urn:t");
        assert_eq!(t.ns_uri(NO_NS), "");
    }

    #[test]
    fn escapes() {
        let mut s = String::new();
        escape_attr("a\"&<>\t\n\r", &mut s);
        assert_eq!(s, "a&quot;&amp;&lt;&gt;&#x9;&#xA;&#xD;");
        let mut s = String::new();
        escape_text("a\"&<>\tå", &mut s);
        assert_eq!(s, "a\"&amp;&lt;&gt;\tå");
    }

    #[test]
    fn rejects_malformed() {
        for s in [
            "",
            "text",
            "<a>",
            "<a></b>",
            "<a b=c/>",
            "<a b='1' b='2'/>",
            "<a>&foo;</a>",
            "<a>&#0;</a>",
            "<a>&#1;</a>",
            "<a>&#xD800;</a>",
            "<a>&#xZZ;</a>",
            "<a>&amp</a>",
            "<a>&#1234567890123;</a>",
            "<p:a/>",
            "<a/><b/>",
            "<a/>x",
            "<!DOCTYPE a [<!ENTITY x 'y'>]><a/>",
            "<a><!ENTITY x 'y'></a>",
            "<a><!-- x </a>",
            "<a><!-- x -- y --></a>",
            "<a><!-- x ---></a>",
            "<a><![CDATA[x</a>",
            "<a b='<'/>",
            "<a xmlns:p=''/>",
            "<a xmlns:xmlns='u'/>",
            "<a xmlns:p='http://www.w3.org/XML/1998/namespace'/>",
            "<a xmlns:p='u' xmlns:q='u' p:x='1' q:x='2'/>",
            "<1a/>",
            "<a b='1'c='2'/>",
            "</a>",
            "<a>]]></a>",
            "<a>\u{0}</a>",
            "<a b='\u{1}'/>",
            "<a/><?xml version='1.0'?>",
            "<a:b:c xmlns:a='u'/>",
            "<a;b/>",
        ] {
            assert!(parse(s).is_err(), "{s:?} should fail");
        }
        assert!(parse("<a xmlns:xml='http://www.w3.org/XML/1998/namespace'/>").is_ok());
    }

    #[test]
    fn enforces_limits() {
        let deep = "<a>".repeat(MAX_DEPTH + 1) + &"</a>".repeat(MAX_DEPTH + 1);
        assert!(parse(&deep).is_err());
        let ok = "<a>".repeat(MAX_DEPTH) + &"</a>".repeat(MAX_DEPTH);
        assert!(parse(&ok).is_ok());
        let big = format!("<a>{}</a>", "x".repeat(MAX_INPUT_BYTES));
        assert!(matches!(parse(&big), Err(TtmlError::TooLarge { .. })));
        let many = format!("<a>{}</a>", "<b/>".repeat(MAX_NODES));
        assert!(parse(&many).is_err());
        let attrs: String = (0..=MAX_ATTRS).map(|i| format!(" a{i}='1'")).collect();
        assert!(parse(&format!("<a{attrs}/>")).is_err());
        // In-scope bindings are capped; sibling redeclarations are fine.
        let decl: String = (0..=MAX_NS_IN_SCOPE)
            .map(|i| format!(" xmlns:p{i}='u{i}'"))
            .collect();
        assert!(parse(&format!("<a{decl}/>")).is_err());
        let siblings = "<b xmlns:p='u'/>".repeat(1000);
        assert!(parse(&format!("<a>{siblings}</a>")).is_ok());
    }

    #[test]
    fn long_namespace_uri_is_not_copied_per_element() {
        // A ~500 kB URI used by 100k-1 elements would need ~50 GB if copied per element.
        let uri = "u".repeat(500_000);
        let body = "<a/>".repeat(MAX_NODES - 1);
        let x = format!("<r xmlns='{uri}'>{body}</r>");
        assert!(x.len() <= MAX_INPUT_BYTES);
        let t0 = std::time::Instant::now();
        let t = parse(&x).unwrap();
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(t.nodes.len(), MAX_NODES);
    }

    #[test]
    fn truncations_and_byte_flips_never_panic() {
        let doc = "<?xml version=\"1.0\"?><tt xmlns=\"http://www.w3.org/ns/ttml\" xml:lang=\"sv\">\
                   <body><div><p begin=\"00:00:01.000\" end='2s'>Hej &amp; åäö<br/>\
                   <![CDATA[x]]><!-- c --></p></div></body></tt>";
        for i in 0..=doc.len() {
            if doc.is_char_boundary(i) {
                let _ = parse(&doc[..i]);
                let _ = parse(&doc[i..]);
            }
        }
        let bytes = doc.as_bytes();
        for i in 0..bytes.len() {
            for &rep in b"<>&\"'/;!?- :" {
                let mut v = bytes.to_vec();
                v[i] = rep;
                if let Ok(s) = std::str::from_utf8(&v) {
                    let _ = parse(s);
                }
            }
        }
    }
}
