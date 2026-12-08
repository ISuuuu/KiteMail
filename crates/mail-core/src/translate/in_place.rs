//! HTML 邮件原位翻译（保留邮件原始排版、样式、图片与链接属性）：
//! 提取可见文本 run（含行内标签），暂存行内属性，分块送译后再填回原 DOM。

use std::collections::HashMap;

use html5ever::interface::QualName;
use html5ever::serialize::{SerializeOpts, TraversalScope};
use html5ever::tendril::TendrilSink;
use html5ever::{parse_document, serialize, Attribute, LocalName, Namespace};
use markup5ever_rcdom::{Handle, NodeData, RcDom, SerializableHandle};

use super::CHUNK;
use crate::html_sanitize::{is_hidden_html_element, MAX_DOM_DEPTH};

/// 位于文本流内部的行内标签：连同周围纯文本作为一个翻译单元，保证句子完整。
const INLINE: &[&str] = &[
    "a", "abbr", "b", "bdi", "bdo", "br", "cite", "code", "data", "dfn", "em", "font", "i", "kbd",
    "label", "mark", "q", "s", "samp", "small", "span", "strike", "strong", "sub", "sup", "time",
    "tt", "u", "var", "wbr",
];

/// 内容永不送去翻译的元素。
const UNSENT: &[&str] = &[
    "script", "style", "head", "title", "noscript", "template", "svg", "math", "textarea", "select",
];

/// 标记翻译片段序号和暂存行内元素属性序号的内部属性名。
pub(super) const RUN_ATTR: &str = "data-hylki-run";
pub(super) const ATTRS_ATTR: &str = "data-hylki-a";

/// 原位翻译工作文档：保留解析后的原 DOM、run 切片范围及暂存属性表。
pub(super) struct InPlace {
    dom: RcDom,
    pub(super) runs: Vec<(Handle, std::ops::Range<usize>)>,
    attrs: Vec<Vec<Attribute>>,
    pub(super) pieces: Vec<String>,
}

impl InPlace {
    pub(super) fn parse(body: &str) -> Self {
        let dom = parse_document(RcDom::default(), Default::default()).one(body);
        let mut runs = Vec::new();
        collect_runs(&dom.document, &mut runs, MAX_DOM_DEPTH);
        let mut attrs = Vec::new();
        let mut pieces: Vec<String> = Vec::new();
        for (i, (parent, range)) in runs.iter().enumerate() {
            let mut html = format!("<div {RUN_ATTR}=\"{i}\">");
            for node in &parent.children.borrow()[range.clone()] {
                stand_in_attrs(node, &mut attrs, MAX_DOM_DEPTH);
                html.push_str(&serialize_node(node));
            }
            html.push_str("</div>");
            match pieces.last_mut() {
                Some(last) if last.len() + html.len() <= CHUNK => last.push_str(&html),
                _ => pieces.push(html),
            }
        }
        Self {
            dom,
            runs,
            attrs,
            pieces,
        }
    }

    /// 把译文片段填回原 DOM：若某个 run 未在结果中出现，则保留原文并恢复原属性。
    pub(super) fn fill(&mut self, translated: &[String]) -> String {
        let mut by_run: HashMap<usize, Vec<Handle>> = HashMap::new();
        // 必须在 serialize 结束前保持所有 RcDom 存活，否则节点内容会被清空。
        let mut answers = Vec::with_capacity(translated.len());
        for piece in translated {
            let dom = parse_document(RcDom::default(), Default::default())
                .one(format!("<body>{piece}</body>"));
            find_runs(&dom.document, &mut by_run, MAX_DOM_DEPTH);
            answers.push(dom);
        }
        for (i, (parent, range)) in self.runs.iter().enumerate().rev() {
            let mut kids = parent.children.borrow_mut();
            match by_run.remove(&i) {
                Some(new_nodes) => {
                    for n in &new_nodes {
                        n.parent.set(Some(std::rc::Rc::downgrade(parent)));
                        restore_attrs(n, &self.attrs, MAX_DOM_DEPTH);
                    }
                    kids.splice(range.clone(), new_nodes);
                }
                None => {
                    for n in &kids[range.clone()] {
                        restore_attrs(n, &self.attrs, MAX_DOM_DEPTH);
                    }
                }
            }
        }
        let mut out = Vec::new();
        let doc: SerializableHandle = self.dom.document.clone().into();
        let _ = serialize(&mut out, &doc, Default::default());
        drop(answers);
        String::from_utf8_lossy(&out).into_owned()
    }
}

fn element_name(node: &Handle) -> Option<String> {
    match &node.data {
        NodeData::Element { name, .. } => Some(name.local.to_string().to_ascii_lowercase()),
        _ => None,
    }
}

fn is_hidden_node(node: &Handle) -> bool {
    match &node.data {
        NodeData::Element { attrs, .. } => is_hidden_html_element(&attrs.borrow()),
        _ => false,
    }
}

fn is_inline(node: &Handle, remaining_depth: usize) -> bool {
    if remaining_depth == 0 {
        return false;
    }
    match &node.data {
        NodeData::Text { .. } | NodeData::Comment { .. } => true,
        NodeData::Element { .. } => {
            element_name(node).is_some_and(|n| INLINE.contains(&n.as_str()))
                && !is_hidden_node(node)
                && node
                    .children
                    .borrow()
                    .iter()
                    .all(|child| is_inline(child, remaining_depth - 1))
        }
        _ => false,
    }
}

fn has_text(node: &Handle, remaining_depth: usize) -> bool {
    if remaining_depth == 0 {
        return false;
    }
    match &node.data {
        NodeData::Text { contents } => contents.borrow().chars().any(char::is_alphanumeric),
        _ => node
            .children
            .borrow()
            .iter()
            .any(|child| has_text(child, remaining_depth - 1)),
    }
}

fn collect_runs(
    node: &Handle,
    runs: &mut Vec<(Handle, std::ops::Range<usize>)>,
    remaining_depth: usize,
) {
    if remaining_depth == 0 {
        return;
    }
    let kids = node.children.borrow();
    let mut i = 0;
    while i < kids.len() {
        if is_inline(&kids[i], remaining_depth) {
            let start = i;
            while i < kids.len() && is_inline(&kids[i], remaining_depth) {
                i += 1;
            }
            if kids[start..i]
                .iter()
                .any(|child| has_text(child, remaining_depth))
            {
                runs.push((node.clone(), start..i));
            }
            continue;
        }
        let child = &kids[i];
        let sent = match element_name(child) {
            Some(name) => !UNSENT.contains(&name.as_str()) && !is_hidden_node(child),
            None => true,
        };
        if sent {
            collect_runs(child, runs, remaining_depth - 1);
        }
        i += 1;
    }
}

fn stand_in_attrs(node: &Handle, saved: &mut Vec<Vec<Attribute>>, remaining_depth: usize) {
    if remaining_depth == 0 {
        return;
    }
    if let NodeData::Element { attrs, .. } = &node.data {
        let mut attrs = attrs.borrow_mut();
        if !attrs.is_empty() {
            let n = saved.len();
            saved.push(std::mem::take(&mut *attrs));
            attrs.push(Attribute {
                name: QualName::new(None, Namespace::from(""), LocalName::from(ATTRS_ATTR)),
                value: n.to_string().into(),
            });
        }
    }
    for c in node.children.borrow().iter() {
        stand_in_attrs(c, saved, remaining_depth - 1);
    }
}

fn restore_attrs(node: &Handle, saved: &[Vec<Attribute>], remaining_depth: usize) {
    if remaining_depth == 0 {
        return;
    }
    if let NodeData::Element { attrs, .. } = &node.data {
        let mut attrs = attrs.borrow_mut();
        let n = attrs
            .iter()
            .find(|a| &*a.name.local == ATTRS_ATTR)
            .and_then(|a| a.value.parse::<usize>().ok());
        attrs.retain(|a| &*a.name.local != ATTRS_ATTR);
        if let Some(original) = n.and_then(|n| saved.get(n)) {
            *attrs = original.clone();
        }
    }
    for c in node.children.borrow().iter() {
        restore_attrs(c, saved, remaining_depth - 1);
    }
}

fn find_runs(node: &Handle, out: &mut HashMap<usize, Vec<Handle>>, remaining_depth: usize) {
    if remaining_depth == 0 {
        return;
    }
    if let NodeData::Element { attrs, .. } = &node.data {
        let n = attrs
            .borrow()
            .iter()
            .find(|a| &*a.name.local == RUN_ATTR)
            .and_then(|a| a.value.trim().parse::<usize>().ok());
        if let Some(n) = n {
            out.insert(n, node.children.borrow().clone());
            return;
        }
    }
    for c in node.children.borrow().iter() {
        find_runs(c, out, remaining_depth - 1);
    }
}

fn serialize_node(node: &Handle) -> String {
    let mut out = Vec::new();
    let handle: SerializableHandle = node.clone().into();
    let opts = SerializeOpts {
        traversal_scope: TraversalScope::IncludeNode,
        ..Default::default()
    };
    let _ = serialize(&mut out, &handle, opts);
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shout(piece: &str) -> String {
        let mut out = String::new();
        let mut in_tag = false;
        for c in piece.chars() {
            match c {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ => {}
            }
            out.extend(if in_tag || c == '>' {
                c.to_lowercase().collect::<Vec<_>>()
            } else {
                c.to_uppercase().collect()
            });
        }
        out
    }

    #[test]
    fn in_place_translation_preserves_styles_attributes_and_hidden_nodes() {
        let body = r##"<!doctype html><html><head><style>.hero{color:#c00}</style></head><body>
            <div style="display:none">preheader text</div>
            <table class="hero" bgcolor="#eee"><tr><td style="padding:20px">Hello <a href="https://example.com/track?id=42" style="color:red">our offer</a>, friend.</td></tr></table>
            <p>Second <b>line</b></p><img src="cid:logo"></body></html>"##;
        let mut doc = InPlace::parse(body);
        assert_eq!(doc.runs.len(), 2, "{:?}", doc.pieces);
        let sent = doc.pieces.concat();
        assert!(
            !sent.contains("preheader") && !sent.contains("example.com") && !sent.contains(".hero"),
            "{sent}"
        );
        let back: Vec<String> = doc.pieces.iter().map(|p| shout(p)).collect();
        let html = doc.fill(&back);
        assert!(html.contains("<style>.hero{color:#c00}</style>"), "{html}");
        assert!(
            html.contains(r#"<td style="padding:20px">HELLO <a href="https://example.com/track?id=42" style="color:red">OUR OFFER</a>, FRIEND.</td>"#),
            "{html}"
        );
        assert!(html.contains("<p>SECOND <b>LINE</b></p>"), "{html}");
        assert!(
            html.contains("preheader text") && html.contains(r##"bgcolor="#eee""##),
            "{html}"
        );
        assert!(
            !html.contains(RUN_ATTR) && !html.contains(ATTRS_ATTR),
            "{html}"
        );
    }

    #[test]
    fn missing_run_in_response_keeps_original_text() {
        let mut doc = InPlace::parse(r#"<p>One <a href="x">two</a></p><p>Three</p>"#);
        let html = doc.fill(&[String::new()]);
        assert!(
            html.contains(r#"<p>One <a href="x">two</a></p><p>Three</p>"#),
            "{html}"
        );
    }
}
