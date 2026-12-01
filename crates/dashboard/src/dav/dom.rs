//! The XML WebDAV clients send (PROPFIND, PROPPATCH, LOCK bodies), read
//! into a small tree with every element's namespace resolved, and written
//! back (dead property values) with the namespace declarations they need.

use quick_xml::{
    NsReader,
    events::Event,
    name::{Namespace, ResolveResult},
};

use crate::s3::xml::esc;

/// The DAV: namespace.
pub const DAV: &str = "DAV:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Element(Element),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// The namespace URI ("" for none).
    pub ns: String,
    pub name: String,
    /// Attributes other than namespace declarations: (namespace, name,
    /// value).
    pub attrs: Vec<(String, String, String)>,
    pub children: Vec<Node>,
}

impl Element {
    pub fn is(&self, ns: &str, name: &str) -> bool {
        self.ns == ns && self.name == name
    }

    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|n| match n {
            Node::Element(e) => Some(e),
            Node::Text(_) => None,
        })
    }

    pub fn child(&self, ns: &str, name: &str) -> Option<&Element> {
        self.elements().find(|e| e.is(ns, name))
    }

    /// The text of the element and its descendants.
    #[cfg(test)]
    pub fn text(&self) -> String {
        let mut out = String::new();
        for n in &self.children {
            match n {
                Node::Text(t) => out.push_str(t),
                Node::Element(e) => out.push_str(&e.text()),
            }
        }
        out
    }

    /// The element written out on its own: every namespace it and its
    /// descendants use is declared where it is used.
    pub fn write(&self) -> String {
        let mut out = String::new();
        write_element(self, &mut out, &mut Vec::new());
        out
    }
}

/// Namespaces declared by the enclosing elements: (prefix, URI).
type Scope = Vec<(String, String)>;

fn write_node(n: &Node, out: &mut String, scope: &mut Scope) {
    match n {
        Node::Text(t) => out.push_str(&esc_text(t)),
        Node::Element(e) => write_element(e, out, scope),
    }
}

fn esc_text(t: &str) -> String {
    esc(t)
}

/// The prefix bound to `ns` in scope, if any.
fn bound(scope: &Scope, ns: &str) -> Option<String> {
    scope
        .iter()
        .rev()
        .find(|(_, u)| u == ns)
        .map(|(p, _)| p.clone())
        .filter(|p| {
            // Not hidden by a later binding of the same prefix.
            scope
                .iter()
                .rev()
                .find(|(q, _)| q == p)
                .map(|(_, u)| u.as_str())
                == Some(ns)
        })
}

fn write_element(e: &Element, out: &mut String, scope: &mut Scope) {
    let mark = scope.len();
    let mut decls = String::new();
    let tag = if e.ns.is_empty() {
        // No namespace: undo a default namespace from outside.
        if scope
            .iter()
            .rev()
            .find(|(p, _)| p.is_empty())
            .is_some_and(|(_, u)| !u.is_empty())
        {
            decls.push_str(" xmlns=\"\"");
            scope.push((String::new(), String::new()));
        }
        e.name.clone()
    } else {
        match bound(scope, &e.ns) {
            Some(p) if p.is_empty() => e.name.clone(),
            Some(p) => format!("{p}:{}", e.name),
            None => {
                let p = format!("ns{}", scope.len());
                decls.push_str(&format!(" xmlns:{p}=\"{}\"", esc(&e.ns)));
                scope.push((p.clone(), e.ns.clone()));
                format!("{p}:{}", e.name)
            }
        }
    };
    let mut attrs = String::new();
    for (ns, name, value) in &e.attrs {
        let key = if ns.is_empty() {
            name.clone()
        } else {
            let p = match bound(scope, ns).filter(|p| !p.is_empty()) {
                Some(p) => p,
                None => {
                    let p = format!("ns{}", scope.len());
                    decls.push_str(&format!(" xmlns:{p}=\"{}\"", esc(ns)));
                    scope.push((p.clone(), ns.clone()));
                    p
                }
            };
            format!("{p}:{name}")
        };
        attrs.push_str(&format!(" {key}=\"{}\"", esc(value)));
    }
    if e.children.is_empty() {
        out.push_str(&format!("<{tag}{decls}{attrs}/>"));
    } else {
        out.push_str(&format!("<{tag}{decls}{attrs}>"));
        for n in &e.children {
            write_node(n, out, scope);
        }
        out.push_str(&format!("</{tag}>"));
    }
    scope.truncate(mark);
}

fn ns_of(r: ResolveResult<'_>) -> Result<String, String> {
    match r {
        ResolveResult::Bound(Namespace(b)) => Ok(b.to_string()),
        ResolveResult::Unbound => Ok(String::new()),
        ResolveResult::Unknown(p) => Err(format!("undeclared namespace prefix {p:?}")),
    }
}

/// Parses a document into its root element.
pub fn parse(text: &str) -> Result<Element, String> {
    let mut r = NsReader::from_str(text);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    loop {
        let (ns, ev) = r
            .read_resolved_event()
            .map_err(|e| format!("not well-formed XML: {e}"))?;
        match ev {
            Event::Start(_) | Event::Empty(_) => {
                let empty = matches!(ev, Event::Empty(_));
                let (Event::Start(s) | Event::Empty(s)) = ev else {
                    unreachable!()
                };
                let ns = ns_of(ns)?;
                let name = s.local_name().as_ref().to_string();
                let mut attrs = Vec::new();
                for a in s.attributes() {
                    let a = a.map_err(|e| format!("not well-formed XML: {e}"))?;
                    let key = a.key;
                    if key.as_ref() == "xmlns" || key.as_ref().starts_with("xmlns:") {
                        continue;
                    }
                    let (ans, local) = r.resolver().resolve_attribute(key);
                    let ans = ns_of(ans)?;
                    let value = a
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map_err(|e| format!("not well-formed XML: {e}"))?
                        .into_owned();
                    attrs.push((ans, local.as_ref().to_string(), value));
                }
                let el = Element {
                    ns,
                    name,
                    attrs,
                    children: Vec::new(),
                };
                if empty {
                    match stack.last_mut() {
                        Some(p) => p.children.push(Node::Element(el)),
                        None if root.is_none() => root = Some(el),
                        None => return Err("more than one root element".into()),
                    }
                } else {
                    stack.push(el);
                }
            }
            Event::End(_) => {
                let el = stack.pop().ok_or("unbalanced end tag")?;
                match stack.last_mut() {
                    Some(p) => p.children.push(Node::Element(el)),
                    None if root.is_none() => root = Some(el),
                    None => return Err("more than one root element".into()),
                }
            }
            Event::Text(t) => {
                let t = t.xml10_content().into_owned();
                push_text(&mut stack, &t)?;
            }
            Event::CData(c) => {
                let t = c.into_inner().into_owned();
                push_text(&mut stack, &t)?;
            }
            Event::GeneralRef(g) => {
                let name = g.as_ref().to_string();
                let c = if let Some(c) = g
                    .resolve_char_ref()
                    .map_err(|e| format!("not well-formed XML: {e}"))?
                {
                    c.to_string()
                } else {
                    match quick_xml::escape::resolve_predefined_entity(&name) {
                        Some(s) => s.to_string(),
                        None => return Err(format!("unknown entity &{name};")),
                    }
                };
                push_text(&mut stack, &c)?;
            }
            Event::Eof => break,
            // Declarations, comments, processing instructions, doctypes.
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("unclosed element".into());
    }
    root.ok_or_else(|| "no root element".into())
}

fn push_text(stack: &mut [Element], t: &str) -> Result<(), String> {
    match stack.last_mut() {
        Some(p) => {
            if let Some(Node::Text(prev)) = p.children.last_mut() {
                prev.push_str(t);
            } else {
                p.children.push(Node::Text(t.to_string()));
            }
            Ok(())
        }
        None if t.trim().is_empty() => Ok(()),
        None => Err("text outside the root element".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_namespaces_and_writes_them_back() {
        let doc = r#"<?xml version="1.0"?>
<D:propertyupdate xmlns:D="DAV:" xmlns:Z="http://example.com/z">
  <D:set><D:prop>
    <Z:author>Ann &amp; Bob</Z:author>
    <Z:nested><x xmlns="http://example.com/x"><y a="1">t</y></x><plain/></Z:nested>
  </D:prop></D:set>
</D:propertyupdate>"#;
        let root = parse(doc).unwrap();
        assert!(root.is(DAV, "propertyupdate"));
        let prop = root.child(DAV, "set").unwrap().child(DAV, "prop").unwrap();
        let props: Vec<&Element> = prop.elements().collect();
        assert_eq!(props[0].ns, "http://example.com/z");
        assert_eq!(props[0].text(), "Ann & Bob");
        let w = props[1].write();
        // Read back alone, it means the same.
        let again = parse(&w).unwrap();
        assert_eq!(&again, props[1]);
        let x = again.elements().next().unwrap();
        assert_eq!(x.ns, "http://example.com/x");
        let plain = again.elements().nth(1).unwrap();
        assert_eq!(plain.ns, "");
        assert!(parse("<a><b></a>").is_err());
        assert!(parse("<p:a/>").is_err());
    }
}
