//! DOM tree. Rc/RefCell based, single-threaded by design (same thread as the
//! window event loop — this is what lets JS mutate the live tree safely).

use std::cell::RefCell;
use std::rc::{Rc, Weak};

pub type NodeRef = Rc<RefCell<Node>>;
pub type WeakNodeRef = Weak<RefCell<Node>>;

/// Stable unique id per node, used as a key by layout/render/JS bindings.
pub type NodeId = usize;

use std::sync::atomic::{AtomicUsize, Ordering};

static NODE_ID: AtomicUsize = AtomicUsize::new(1);

pub fn next_node_id() -> NodeId {
    NODE_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    Document,
    Doctype(String),
    Element(ElementData),
    Text(String),
    Comment(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ElementData {
    /// Lowercase tag name (`div`, `h1`, ...).
    pub name: String,
    /// Attribute list, lowercase names, document order preserved.
    pub attributes: Vec<(String, String)>,
}

impl ElementData {
    pub fn new(name: &str) -> Self {
        ElementData {
            name: name.to_ascii_lowercase(),
            attributes: Vec::new(),
        }
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.attributes
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn set_attr(&mut self, name: &str, value: &str) {
        let lname = name.to_ascii_lowercase();
        if let Some(slot) = self.attributes.iter_mut().find(|(k, _)| *k == lname) {
            slot.1 = value.to_string();
        } else {
            self.attributes.push((lname, value.to_string()));
        }
    }

    pub fn classes(&self) -> impl Iterator<Item = &str> {
        self.attr("class").unwrap_or("").split_ascii_whitespace()
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.classes().any(|c| c == class)
    }
}

#[derive(Debug)]
pub struct Node {
    pub kind: NodeKind,
    pub parent: Option<WeakNodeRef>,
    pub children: Vec<NodeRef>,
    pub id: NodeId,
}

impl Node {
    pub fn new(kind: NodeKind) -> NodeRef {
        Rc::new(RefCell::new(Node {
            kind,
            parent: None,
            children: Vec::new(),
            id: next_node_id(),
        }))
    }

    pub fn element(name: &str) -> NodeRef {
        Node::new(NodeKind::Element(ElementData::new(name)))
    }

    pub fn text(text: &str) -> NodeRef {
        Node::new(NodeKind::Text(text.to_string()))
    }
}

impl Drop for Node {
    /// Free a deep subtree iteratively: the default drop glue recurses once
    /// per nesting level and overflows the stack on trees built by scripts.
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack = vec![std::mem::take(&mut self.children)];
        while let Some(children) = stack.pop() {
            for child in children {
                // only the last owner frees a node; other owners just decrement
                if let Ok(cell) = Rc::try_unwrap(child) {
                    let mut node = cell.into_inner();
                    if !node.children.is_empty() {
                        stack.push(std::mem::take(&mut node.children));
                    }
                }
            }
        }
    }
}

// ---- tree helpers (free functions because RefCell needs explicit borrows) ----

pub fn is_element(node: &NodeRef) -> bool {
    matches!(node.borrow().kind, NodeKind::Element(_))
}

pub fn element_data(node: &NodeRef) -> Option<std::cell::Ref<'_, ElementData>> {
    let b = node.borrow();
    if matches!(b.kind, NodeKind::Element(_)) {
        // Reborrow through a mapping to keep lifetime tied to `node`.
        Some(std::cell::Ref::map(b, |n| match &n.kind {
            NodeKind::Element(e) => e,
            _ => unreachable!(),
        }))
    } else {
        None
    }
}

pub fn tag_name(node: &NodeRef) -> String {
    match &node.borrow().kind {
        NodeKind::Element(e) => e.name.clone(),
        NodeKind::Document => "#document".into(),
        NodeKind::Text(_) => "#text".into(),
        NodeKind::Comment(_) => "#comment".into(),
        NodeKind::Doctype(_) => "#doctype".into(),
    }
}

pub fn attr(node: &NodeRef, name: &str) -> Option<String> {
    element_data(node).and_then(|e| e.attr(name).map(|s| s.to_string()))
}

/// Append `child`, detaching it from any previous parent first (a node has
/// exactly one parent, so re-parenting is also a move).
pub fn append_child(parent: &NodeRef, child: NodeRef) {
    let old = child.borrow().parent.as_ref().and_then(|w| w.upgrade());
    if let Some(old) = old {
        remove_child(&old, &child);
    }
    child.borrow_mut().parent = Some(Rc::downgrade(parent));
    parent.borrow_mut().children.push(child);
}

/// Append a text node, coalescing into the previous sibling text node when
/// present. Keeps the tree (and later shaping caches) compact.
pub fn append_text(parent: &NodeRef, text: &str) {
    if text.is_empty() {
        return;
    }
    let p = parent.borrow_mut();
    if let Some(last) = p.children.last() {
        let mut lb = last.borrow_mut();
        if let NodeKind::Text(t) = &mut lb.kind {
            t.push_str(text);
            return;
        }
    }
    drop(p);
    append_child(parent, Node::text(text));
}

pub fn remove_child(parent: &NodeRef, child: &NodeRef) -> bool {
    let mut p = parent.borrow_mut();
    let before = p.children.len();
    p.children.retain(|c| !Rc::ptr_eq(c, child));
    if p.children.len() != before {
        child.borrow_mut().parent = None;
        true
    } else {
        false
    }
}

pub fn truncate_children(parent: &NodeRef) {
    let mut p = parent.borrow_mut();
    for c in p.children.drain(..) {
        c.borrow_mut().parent = None;
    }
}

/// Strong refs to all element children.
pub fn child_elements(node: &NodeRef) -> Vec<NodeRef> {
    node.borrow()
        .children
        .iter()
        .filter(|c| is_element(c))
        .cloned()
        .collect()
}

/// Walk from `node` up to (excluding) the document root.
pub struct Ancestors {
    current: Option<NodeRef>,
}

impl Iterator for Ancestors {
    type Item = NodeRef;
    fn next(&mut self) -> Option<NodeRef> {
        let cur = self.current.take()?;
        self.current = cur.borrow().parent.as_ref().and_then(|w| w.upgrade());
        if matches!(cur.borrow().kind, NodeKind::Document) {
            return None;
        }
        Some(cur)
    }
}

/// Parent chain, excluding `node` itself, up to (excluding) the Document.
pub fn ancestors(node: &NodeRef) -> Ancestors {
    let parent = node.borrow().parent.as_ref().and_then(|w| w.upgrade());
    Ancestors { current: parent }
}

/// Depth-first pre-order walk yielding every node.
pub fn walk(root: &NodeRef) -> Vec<NodeRef> {
    let mut out = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(n) = stack.pop() {
        let children = n.borrow().children.clone();
        for c in children.into_iter().rev() {
            stack.push(c);
        }
        out.push(n);
    }
    out
}

pub fn find_by_id(root: &NodeRef, id: &str) -> Option<NodeRef> {
    walk(root).into_iter().find(|n| {
        element_data(n)
            .map(|e| e.attr("id") == Some(id))
            .unwrap_or(false)
    })
}

/// First element matching tag name, case-insensitive.
pub fn find_by_tag(root: &NodeRef, tag: &str) -> Option<NodeRef> {
    let tag = tag.to_ascii_lowercase();
    walk(root)
        .into_iter()
        .find(|n| element_data(n).map(|e| e.name == tag).unwrap_or(false))
}

/// First element carrying `class`.
pub fn find_by_class(root: &NodeRef, class: &str) -> Option<NodeRef> {
    walk(root)
        .into_iter()
        .find(|n| element_data(n).map(|e| e.has_class(class)).unwrap_or(false))
}

/// Parse an integer attribute (`width`, `height`, ...).
pub fn int_attr(node: &NodeRef, name: &str) -> Option<i64> {
    attr(node, name)?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tree() -> NodeRef {
        let doc = Node::new(NodeKind::Document);
        let html = Node::element("html");
        let body = Node::element("body");
        let div = Node::element("div");
        div.borrow_mut().kind = NodeKind::Element(ElementData {
            name: "div".into(),
            attributes: vec![
                ("id".into(), "main".into()),
                ("class".into(), "box big".into()),
            ],
        });
        let p = Node::element("p");
        append_child(&doc, html.clone());
        append_child(&html, body.clone());
        append_child(&body, div.clone());
        append_child(&div, p.clone());
        append_text(&p, "hello ");
        append_text(&p, "world");
        doc
    }

    #[test]
    fn text_coalesces() {
        let doc = sample_tree();
        let div = find_by_id(&doc, "main").unwrap();
        let binding = div.borrow();
        let p = binding.children[0].clone();
        drop(binding);
        assert_eq!(p.borrow().children.len(), 1);
        let kind = p.borrow().children[0].borrow().kind.clone();
        assert_eq!(kind, NodeKind::Text("hello world".into()));
    }

    #[test]
    fn attributes_lookup() {
        let doc = sample_tree();
        let div = find_by_id(&doc, "main").unwrap();
        let e = element_data(&div).unwrap();
        assert_eq!(e.attr("id"), Some("main"));
        assert_eq!(e.attr("ID"), Some("main")); // case-insensitive
        assert!(e.has_class("big"));
        assert!(!e.has_class("small"));
    }

    #[test]
    fn ancestors_walk() {
        let doc = sample_tree();
        let div = find_by_id(&doc, "main").unwrap();
        let names: Vec<String> = ancestors(&div).map(|a| tag_name(&a)).collect();
        assert_eq!(names, vec!["body", "html"]);
    }

    #[test]
    fn walk_is_preorder() {
        let doc = sample_tree();
        let names: Vec<String> = walk(&doc)
            .iter()
            .map(tag_name)
            .filter(|n| !n.starts_with('#'))
            .collect();
        assert_eq!(names, vec!["html", "body", "div", "p"]);
    }

    #[test]
    fn unique_ids() {
        let a = Node::element("a");
        let b = Node::element("b");
        assert_ne!(a.borrow().id, b.borrow().id);
    }

    #[test]
    fn remove_and_truncate() {
        let doc = sample_tree();
        let div = find_by_id(&doc, "main").unwrap();
        let p = div.borrow().children[0].clone();
        assert!(remove_child(&div, &p));
        assert_eq!(div.borrow().children.len(), 0);
        assert!(p.borrow().parent.is_none());
        truncate_children(&doc);
        assert_eq!(doc.borrow().children.len(), 0);
    }

    #[test]
    fn append_child_moves_and_detaches() {
        let a = Node::element("a");
        let b = Node::element("b");
        let child = Node::element("c");
        append_child(&a, child.clone());
        append_child(&b, child.clone());
        // moved: gone from the old parent, present exactly once in the new one
        assert_eq!(a.borrow().children.len(), 0);
        assert_eq!(b.borrow().children.len(), 1);
        let parent = child.borrow().parent.as_ref().and_then(|w| w.upgrade());
        assert!(parent.is_some_and(|p| Rc::ptr_eq(&p, &b)));
        // re-appending to the same parent moves to the end without duplicating
        let first = Node::element("d");
        append_child(&a, first);
        append_child(&a, child.clone());
        append_child(&a, child.clone());
        let names: Vec<String> = a.borrow().children.iter().map(tag_name).collect();
        assert_eq!(names, vec!["d", "c"]);
    }

    #[test]
    fn deep_tree_is_freed_without_recursing() {
        // 2 MB of stack: recursive drop glue would overflow at this depth
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let root = Node::element("div");
                let mut cur = root.clone();
                for _ in 0..300_000 {
                    let child = Node::element("div");
                    append_child(&cur, child.clone());
                    cur = child;
                }
                drop(cur);
                drop(root);
            })
            .unwrap();
        assert!(handle.join().is_ok());
    }

    #[test]
    fn set_attr_upsert() {
        let el = Node::element("img");
        {
            let mut e = el.borrow_mut();
            if let NodeKind::Element(d) = &mut e.kind {
                d.set_attr("src", "a.png");
                d.set_attr("SRC", "b.png"); // upsert same (case-insensitive) key
                d.set_attr("width", "120");
            }
        }
        assert_eq!(attr(&el, "src"), Some("b.png".into()));
        assert_eq!(attr(&el, "width"), Some("120".into()));
        assert_eq!(el.borrow().children.len(), 0);
        assert_eq!(int_attr(&el, "width"), Some(120));
    }
}
