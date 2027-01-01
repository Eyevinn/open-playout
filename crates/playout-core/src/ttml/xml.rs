//! A small, strict XML reader and writer for the TTML subset (issue #37).
//!
//! Supported: XML declaration and processing instructions (skipped), comments (skipped),
//! elements with single- or double-quoted attributes, character data, CDATA sections, the five
//! predefined entities and numeric character references, and namespace resolution
//! (`xmlns`, `xmlns:p`, the implicit `xml` prefix).
//!
//! Rejected with an error: `<!DOCTYPE` and any other markup declaration (no entity expansion),
//! unknown entities, undeclared prefixes, mismatched or unclosed tags, duplicate attributes,
//! text outside the root element, and inputs over the size, depth or node limits.
//!
//! The reader is iterative (no recursion on input depth) and never panics: it only slices the
//! input at ASCII delimiters, which are always UTF-8 character boundaries.

use super::TtmlError;

/// XML namespace bound to the `xml` prefix.
pub const NS_XML: &str = "http://www.w3.org/XML/1998/namespace";
/// Namespace of `xmlns` / `xmlns:*` attributes.
pub const NS_XMLNS: &str = "http://www.w3.org/2000/xmlns/";

/// Largest accepted input (bytes). Matches the `tams-client` object cap.
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
/// Deepest accepted element nesting.
pub const MAX_DEPTH: usize = 64;
/// Most nodes (elements + text runs) in one document.
pub const MAX_NODES: usize = 100_000;
/// Most attributes on one element.
pub const MAX_ATTRS: usize = 64;

/// An attribute with its resolved namespace (`""` when unprefixed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    /// Name as written, e.g. `ttp:frameRate`.
    pub qname: String,
    /// Resolved namespace URI, `""` for an unprefixed attribute.
    pub ns: String,
    /// Local part of the name.
    pub local: String,
    /// Unescaped value.
    pub value: String,
}

/// An element with its resolved namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// Name as written, e.g. `tt:p` or `p`.
    pub qname: String,
    /// Resolved namespace URI (`""` if none is in scope).
    pub ns: String,
    /// Local part of the name.
    pub local: String,
    /// Attributes in document order (namespace declarations included).
    pub attrs: Vec<Attr>,
    /// Child nodes in document order.
    pub children: Vec<Node>,
}

/// A child node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    /// A child element.
    Element(Element),
    /// Character data (entities resolved, CDATA merged in).
    Text(String),
}

impl Element {
    /// Value of the attribute with namespace `ns` and local name `local`.
    pub fn attr(&self, ns: &str, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.ns == ns && a.local == local)
            .map(|a| a.value.as_str())
    }

    /// Whether this element is `{ns}local`.
    pub fn is(&self, ns: &str, local: &str) -> bool {
        self.ns == ns && self.local == local
    }

    /// Child elements in order.
    pub fn child_elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|n| match n {
            Node::Element(e) => Some(e),
            Node::Text(_) => None,
        })
    }

    /// Write the start tag without its closing `>` (`<name attr="v"`).
    pub fn write_open_tag(&self, out: &mut String) {
        out.push('<');
        out.push_str(&self.qname);
        for a in &self.attrs {
            out.push(' ');
            out.push_str(&a.qname);
            out.push_str("=\"");
            escape_into(&a.value, true, out);
            out.push('"');
        }
    }

    /// Serialise the element (and its subtree) as XML.
    pub fn write(&self, out: &mut String) {
        // Iterative to stay safe regardless of depth.
        enum Step<'a> {
            Open(&'a Element),
            Close(&'a Element),
            Text(&'a str),
        }
        let mut stack = vec![Step::Open(self)];
        while let Some(s) = stack.pop() {
            match s {
                Step::Open(e) => {
                    e.write_open_tag(out);
                    if e.children.is_empty() {
                        out.push_str("/>");
                        continue;
                    }
                    out.push('>');
                    stack.push(Step::Close(e));
                    for c in e.children.iter().rev() {
                        stack.push(match c {
                            Node::Element(ce) => Step::Open(ce),
                            Node::Text(t) => Step::Text(t),
                        });
                    }
                }
                Step::Close(e) => {
                    out.push_str("</");
                    out.push_str(&e.qname);
                    out.push('>');
                }
                Step::Text(t) => escape_into(t, false, out),
            }
        }
    }
}

/// Append character data, escaped.
pub fn escape_text(s: &str, out: &mut String) {
    escape_into(s, false, out)
}

fn escape_into(s: &str, attr: bool, out: &mut String) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"),
            '\t' if attr => out.push_str("&#x9;"),
            '\n' if attr => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            c => out.push(c),
        }
    }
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

/// Element under construction, with the namespace bindings it introduced.
struct Open {
    el: Element,
    /// Number of bindings this element pushed onto the scope stack.
    bindings: usize,
    /// Byte offset of the start tag, for error messages.
    at: usize,
}

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    pos: usize,
    nodes: usize,
    /// (prefix, uri); `""` prefix = default namespace.
    scope: Vec<(String, String)>,
}

/// Parse a complete XML document and return its root element.
pub fn parse(input: &str) -> Result<Element, TtmlError> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(TtmlError::TooLarge {
            bytes: input.len(),
            max: MAX_INPUT_BYTES,
        });
    }
    let s = input.strip_prefix('\u{feff}').unwrap_or(input);
    // XML 1.0 Char production: no C0 controls other than tab/LF/CR, no U+FFFE/U+FFFF.
    if let Some(i) = s.find(|c: char| {
        (c < ' ' && !matches!(c, '\t' | '\n' | '\r')) || c == '\u{fffe}' || c == '\u{ffff}'
    }) {
        return Err(err(i, "character not allowed in XML"));
    }
    let mut p = Parser {
        s,
        b: s.as_bytes(),
        pos: 0,
        nodes: 0,
        scope: Vec::new(),
    };
    p.run()
}

impl<'a> Parser<'a> {
    fn starts(&self, pat: &str) -> bool {
        self.b[self.pos..].starts_with(pat.as_bytes())
    }

    /// Byte offset of `pat` at or after `from`.
    fn find(&self, from: usize, pat: &str) -> Option<usize> {
        let pat = pat.as_bytes();
        self.b
            .get(from..)?
            .windows(pat.len())
            .position(|w| w == pat)
            .map(|i| from + i)
    }

    fn skip_ws(&mut self) {
        while self.pos < self.b.len() && is_ws(self.b[self.pos]) {
            self.pos += 1;
        }
    }

    fn count_node(&mut self) -> Result<(), TtmlError> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(err(self.pos, format!("more than {MAX_NODES} nodes")));
        }
        Ok(())
    }

    fn name(&mut self) -> Result<&'a str, TtmlError> {
        let start = self.pos;
        while self.pos < self.b.len() {
            let c = self.b[self.pos];
            if is_ws(c) || matches!(c, b'/' | b'>' | b'=' | b'<' | b'"' | b'\'' | b'&') {
                break;
            }
            self.pos += 1;
        }
        let n = &self.s[start..self.pos];
        let ok = !n.is_empty()
            && !n.starts_with(':')
            && !n.ends_with(':')
            && n.bytes().filter(|&c| c == b':').count() <= 1
            && !n.as_bytes()[0].is_ascii_digit()
            && !matches!(n.as_bytes()[0], b'-' | b'.');
        if !ok {
            return Err(err(start, format!("invalid name {n:?}")));
        }
        Ok(n)
    }

    fn resolve(&self, prefix: &str, at: usize) -> Result<String, TtmlError> {
        if prefix == "xml" {
            return Ok(NS_XML.to_string());
        }
        match self.scope.iter().rev().find(|(p, _)| p == prefix) {
            Some((_, uri)) => Ok(uri.clone()),
            None if prefix.is_empty() => Ok(String::new()),
            None => Err(err(at, format!("undeclared namespace prefix {prefix:?}"))),
        }
    }

    fn run(&mut self) -> Result<Element, TtmlError> {
        let mut stack: Vec<Open> = Vec::new();
        let mut root: Option<Element> = None;
        let mut text = String::new();
        while self.pos < self.b.len() {
            if self.b[self.pos] != b'<' {
                // Character data up to the next markup.
                let end = self.find(self.pos, "<").unwrap_or(self.b.len());
                let raw = &self.s[self.pos..end];
                if stack.is_empty() {
                    if !raw.bytes().all(is_ws) {
                        return Err(err(self.pos, "text outside the root element"));
                    }
                } else {
                    if raw.contains("]]>") {
                        return Err(err(self.pos, "']]>' in character data"));
                    }
                    unescape_into(raw, self.pos, &mut text)?;
                }
                self.pos = end;
                continue;
            }
            if self.starts("<?") {
                let end = self
                    .find(self.pos + 2, "?>")
                    .ok_or_else(|| err(self.pos, "unterminated processing instruction"))?;
                self.pos = end + 2;
            } else if self.starts("<!--") {
                let end = self
                    .find(self.pos + 4, "-->")
                    .ok_or_else(|| err(self.pos, "unterminated comment"))?;
                self.pos = end + 3;
            } else if self.starts("<![CDATA[") {
                if stack.is_empty() {
                    return Err(err(self.pos, "CDATA outside the root element"));
                }
                let start = self.pos + 9;
                let end = self
                    .find(start, "]]>")
                    .ok_or_else(|| err(self.pos, "unterminated CDATA section"))?;
                text.push_str(&self.s[start..end]);
                self.pos = end + 3;
            } else if self.starts("<!") {
                return Err(TtmlError::Unsupported(
                    "DOCTYPE and markup declarations are not accepted".into(),
                ));
            } else if self.starts("</") {
                let at = self.pos;
                self.pos += 2;
                let name = self.name()?;
                self.skip_ws();
                if self.b.get(self.pos) != Some(&b'>') {
                    return Err(err(self.pos, "expected '>' in end tag"));
                }
                self.pos += 1;
                let mut open = stack
                    .pop()
                    .ok_or_else(|| err(at, format!("unexpected end tag </{name}>")))?;
                if open.el.qname != name {
                    return Err(err(
                        at,
                        format!("end tag </{name}> does not match <{}>", open.el.qname),
                    ));
                }
                flush_text(&mut text, &mut open.el, &mut self.nodes)?;
                let len = self.scope.len();
                self.scope.truncate(len - open.bindings.min(len));
                match stack.last_mut() {
                    Some(parent) => parent.el.children.push(Node::Element(open.el)),
                    None => root = Some(open.el),
                }
            } else {
                if root.is_some() && stack.is_empty() {
                    return Err(err(self.pos, "more than one root element"));
                }
                if let Some(parent) = stack.last_mut() {
                    flush_text(&mut text, &mut parent.el, &mut self.nodes)?;
                }
                let (open, empty) = self.start_tag()?;
                self.count_node()?;
                if empty {
                    let len = self.scope.len();
                    self.scope.truncate(len - open.bindings.min(len));
                    match stack.last_mut() {
                        Some(parent) => parent.el.children.push(Node::Element(open.el)),
                        None => root = Some(open.el),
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
            return Err(err(
                open.at,
                format!("unclosed element <{}>", open.el.qname),
            ));
        }
        root.ok_or_else(|| err(self.pos, "no root element"))
    }

    /// Parse `<name attr="v" ...>` or `.../>` starting at `<`. Returns the element and whether
    /// it was self-closing. Pushes its namespace bindings onto the scope.
    fn start_tag(&mut self) -> Result<(Open, bool), TtmlError> {
        let at = self.pos;
        self.pos += 1;
        let qname = self.name()?;
        let mut raw: Vec<(&'a str, String, usize)> = Vec::new();
        let empty;
        loop {
            let had_ws = self.pos < self.b.len() && is_ws(self.b[self.pos]);
            self.skip_ws();
            match self.b.get(self.pos) {
                None => return Err(err(at, "unterminated start tag")),
                Some(b'>') => {
                    self.pos += 1;
                    empty = false;
                    break;
                }
                Some(b'/') => {
                    if self.b.get(self.pos + 1) != Some(&b'>') {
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
                    if self.b.get(self.pos) != Some(&b'=') {
                        return Err(err(self.pos, format!("expected '=' after {an}")));
                    }
                    self.pos += 1;
                    self.skip_ws();
                    let q = match self.b.get(self.pos) {
                        Some(&q @ (b'"' | b'\'')) => q,
                        _ => return Err(err(self.pos, "expected quoted attribute value")),
                    };
                    let vstart = self.pos + 1;
                    let vend = self.b[vstart..]
                        .iter()
                        .position(|&c| c == q)
                        .map(|i| vstart + i)
                        .ok_or_else(|| err(a_at, "unterminated attribute value"))?;
                    let rawv = &self.s[vstart..vend];
                    if rawv.contains('<') {
                        return Err(err(vstart, "'<' in attribute value"));
                    }
                    let mut v = String::new();
                    unescape_into(rawv, vstart, &mut v)?;
                    // Attribute value normalisation for literal whitespace (XML 1.0 §3.3.3).
                    let v = normalise_attr_ws(rawv, v);
                    self.pos = vend + 1;
                    if raw.iter().any(|(n, _, _)| *n == an) {
                        return Err(err(a_at, format!("duplicate attribute {an}")));
                    }
                    if raw.len() >= MAX_ATTRS {
                        return Err(err(a_at, format!("more than {MAX_ATTRS} attributes")));
                    }
                    raw.push((an, v, a_at));
                }
            }
        }
        // Namespace declarations first, then resolve names.
        let mut bindings = 0;
        for (n, v, a_at) in &raw {
            let prefix = if *n == "xmlns" {
                Some("")
            } else {
                n.strip_prefix("xmlns:")
            };
            if let Some(prefix) = prefix {
                if prefix == "xml" || prefix == "xmlns" {
                    return Err(err(*a_at, format!("reserved prefix {prefix:?}")));
                }
                if !prefix.is_empty() && v.is_empty() {
                    return Err(err(*a_at, "empty namespace for a prefix"));
                }
                self.scope.push((prefix.to_string(), v.clone()));
                bindings += 1;
            }
        }
        let (prefix, local) = split_qname(qname);
        let ns = match self.resolve(prefix, at) {
            Ok(ns) => ns,
            Err(e) => {
                let len = self.scope.len();
                self.scope.truncate(len - bindings);
                return Err(e);
            }
        };
        let mut attrs = Vec::with_capacity(raw.len());
        for (n, value, a_at) in raw {
            let (p, l) = split_qname(n);
            let ans = if n == "xmlns" || p == "xmlns" {
                NS_XMLNS.to_string()
            } else if p.is_empty() {
                String::new()
            } else {
                match self.resolve(p, a_at) {
                    Ok(ns) => ns,
                    Err(e) => {
                        let len = self.scope.len();
                        self.scope.truncate(len - bindings);
                        return Err(e);
                    }
                }
            };
            if attrs
                .iter()
                .any(|a: &Attr| !ans.is_empty() && a.ns == ans && a.local == l)
            {
                let len = self.scope.len();
                self.scope.truncate(len - bindings);
                return Err(err(a_at, format!("duplicate attribute {{{ans}}}{l}")));
            }
            attrs.push(Attr {
                qname: n.to_string(),
                ns: ans,
                local: l.to_string(),
                value,
            });
        }
        Ok((
            Open {
                el: Element {
                    qname: qname.to_string(),
                    ns,
                    local: local.to_string(),
                    attrs,
                    children: Vec::new(),
                },
                bindings,
                at,
            },
            empty,
        ))
    }
}

fn split_qname(n: &str) -> (&str, &str) {
    match n.split_once(':') {
        Some((p, l)) => (p, l),
        None => ("", n),
    }
}

fn flush_text(text: &mut String, el: &mut Element, nodes: &mut usize) -> Result<(), TtmlError> {
    if text.is_empty() {
        return Ok(());
    }
    *nodes += 1;
    if *nodes > MAX_NODES {
        return Err(err(0, format!("more than {MAX_NODES} nodes")));
    }
    el.children.push(Node::Text(std::mem::take(text)));
    Ok(())
}

/// Literal tab/CR/LF in an attribute value become spaces; character references keep their
/// character. Only applies when the raw value contains such whitespace (rare).
fn normalise_attr_ws(raw: &str, unescaped: String) -> String {
    if !raw.bytes().any(|c| matches!(c, b'\t' | b'\r' | b'\n')) {
        return unescaped;
    }
    let mut out = String::new();
    let mut rest = raw;
    while let Some(i) = rest.find('&') {
        out.extend(rest[..i].chars().map(|c| {
            if matches!(c, '\t' | '\r' | '\n') {
                ' '
            } else {
                c
            }
        }));
        let after = &rest[i..];
        let end = after.find(';').map(|e| e + 1).unwrap_or(after.len());
        let mut tmp = String::new();
        // Already validated by unescape_into.
        let _ = unescape_into(&after[..end], 0, &mut tmp);
        out.push_str(&tmp);
        rest = &after[end..];
    }
    out.extend(rest.chars().map(|c| {
        if matches!(c, '\t' | '\r' | '\n') {
            ' '
        } else {
            c
        }
    }));
    out
}

/// Append `raw` to `out`, resolving predefined entities and character references.
fn unescape_into(raw: &str, base: usize, out: &mut String) -> Result<(), TtmlError> {
    let mut rest = raw;
    let mut off = base;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let semi = after
            .find(';')
            .filter(|&s| s <= 12)
            .ok_or_else(|| err(off + i, "unterminated entity reference"))?;
        let ent = &after[..semi];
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
                    return Err(err(off + i, format!("unknown entity &{ent};")));
                };
                code.filter(|&c| c != 0)
                    .and_then(char::from_u32)
                    .ok_or_else(|| err(off + i, format!("invalid character reference &{ent};")))?
            }
        };
        out.push(c);
        let consumed = i + 1 + semi + 1;
        rest = &rest[consumed..];
        off += consumed;
    }
    out.push_str(rest);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(s: &str) -> String {
        let mut out = String::new();
        parse(s).unwrap().write(&mut out);
        out
    }

    #[test]
    fn parses_namespaces_attributes_and_entities() {
        let e = parse(
            "\u{feff}<?xml version=\"1.0\"?><!-- c --><tt xmlns='http://www.w3.org/ns/ttml' \
             xmlns:ttp=\"http://www.w3.org/ns/ttml#parameter\" ttp:frameRate=\"25\" xml:lang=\"sv\">\
             <body><p a=\"x &amp; &#x3C;y&#62;\">A &lt;b&gt; <![CDATA[<raw>]]> &#229;</p></body></tt>",
        )
        .unwrap();
        assert!(e.is("http://www.w3.org/ns/ttml", "tt"));
        assert_eq!(
            e.attr("http://www.w3.org/ns/ttml#parameter", "frameRate"),
            Some("25")
        );
        assert_eq!(e.attr(NS_XML, "lang"), Some("sv"));
        let body = e.child_elements().next().unwrap();
        assert!(body.is("http://www.w3.org/ns/ttml", "body"));
        let p = body.child_elements().next().unwrap();
        assert_eq!(p.attr("", "a"), Some("x & <y>"));
        assert_eq!(p.children, vec![Node::Text("A <b> <raw> å".into())]);
    }

    #[test]
    fn prefixed_elements_resolve() {
        let e = parse(r#"<tt:tt xmlns:tt="urn:t"><tt:p/></tt:tt>"#).unwrap();
        assert!(e.is("urn:t", "tt"));
        assert!(e.child_elements().next().unwrap().is("urn:t", "p"));
    }

    #[test]
    fn writes_back_escaped() {
        assert_eq!(
            round_trip(r#"<a b="&quot;&amp;" c='x&#10;y'>t&amp;&lt;<e/></a>"#),
            r#"<a b="&quot;&amp;" c="x&#xA;y">t&amp;&lt;<e/></a>"#
        );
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
            "<a>&#xD800;</a>",
            "<a>&#xZZ;</a>",
            "<a>&amp</a>",
            "<p:a/>",
            "<a/><b/>",
            "<a/>x",
            "<!DOCTYPE a [<!ENTITY x 'y'>]><a/>",
            "<a><!-- x </a>",
            "<a><![CDATA[x</a>",
            "<a b='<'/>",
            "<a xmlns:p=''/>",
            "<a xmlns:p='u' xmlns:q='u' p:x='1' q:x='2'/>",
            "<1a/>",
            "<a b='1'c='2'/>",
            "</a>",
            "<a>]]></a>",
            "<a>\u{0}</a>",
            "<a b='\u{1}'/>",
        ] {
            assert!(parse(s).is_err(), "{s:?} should fail");
        }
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
            for &rep in b"<>&\"'/;!? " {
                let mut v = bytes.to_vec();
                v[i] = rep;
                if let Ok(s) = std::str::from_utf8(&v) {
                    let _ = parse(s);
                }
            }
        }
    }
}
