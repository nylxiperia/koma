use scraper::{ElementRef, Html, Node, Selector};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};

type Result<T> = std::result::Result<T, &'static str>;
const MAX_SELECTORS: usize = 256;
const MAX_DOCUMENTS: usize = 64;
const MAX_HTML_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;

struct Documents<NodeId> {
    documents: VecDeque<(u64, ParsedDocument<NodeId>)>,
    selectors: HashMap<String, Selector>,
}

struct ParsedDocument<NodeId> {
    input_bytes: usize,
    html: Html,
    ids: Vec<NodeId>,
    keys: HashMap<NodeId, usize>,
}

fn cached_selector<'a>(
    cache: &'a mut HashMap<String, Selector>,
    m: &Value,
) -> Result<&'a Selector> {
    let query = m["query"].as_str().ok_or("missing selector")?;
    if !cache.contains_key(query) {
        let selector = Selector::parse(query).map_err(|_| "invalid selector")?;
        if cache.len() >= MAX_SELECTORS {
            cache.clear();
        }
        cache.insert(query.to_owned(), selector);
    }
    cache.get(query).ok_or("missing selector")
}

// scraper doesn't re-export its NodeId. Infer it once for the whole runtime
// and let the native callback own the concrete collection without type erasure.
pub fn documents() -> impl Fn(&Value) -> Result<Value> {
    documents_with_limits(MAX_HTML_BYTES, MAX_TOTAL_BYTES)
}

fn documents_with_limits(single: usize, total_limit: usize) -> impl Fn(&Value) -> Result<Value> {
    let state = std::cell::RefCell::new(Documents {
        documents: VecDeque::new(),
        selectors: HashMap::new(),
    });
    move |m| {
        let doc = m
            .get("doc")
            .unwrap_or(&m["key"])
            .as_u64()
            .ok_or("missing document key")?;
        let Documents {
            documents,
            selectors,
        } = &mut *state.borrow_mut();
        match m["function"].as_str() {
            Some("parse") => {
                let input = m["data"].as_str().ok_or("missing HTML")?;
                if input.len() > single.min(total_limit) {
                    return Err("HTML exceeds document size limit");
                }
                documents.retain(|(id, _)| *id != doc);
                let mut total =
                    input.len() + documents.iter().map(|(_, d)| d.input_bytes).sum::<usize>();
                while documents.len() >= MAX_DOCUMENTS || total > total_limit {
                    if let Some((_, oldest)) = documents.pop_front() {
                        total -= oldest.input_bytes;
                    }
                }
                let html = Html::parse_document(input);
                let ids: Vec<_> = html.tree.nodes().map(|node| node.id()).collect();
                let keys = ids
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(i, id)| (id, i))
                    .collect();
                documents.push_back((
                    doc,
                    ParsedDocument {
                        input_bytes: input.len(),
                        html,
                        ids,
                        keys,
                    },
                ));
                return Ok(Value::Null);
            }
            Some("dispose") => {
                documents.retain(|(id, _)| *id != doc);
                return Ok(Value::Null);
            }
            _ => {}
        }
        let (
            _,
            ParsedDocument {
                html, ids, keys, ..
            },
        ) = documents
            .iter()
            .find(|(id, _)| *id == doc)
            .ok_or("document disposed")?;
        let action = m["function"].as_str().ok_or("missing DOM operation")?;
        let key = |el: ElementRef<'_>| keys[&el.id()];
        match action {
            "querySelector" => {
                return Ok(json!(
                    html.select(cached_selector(selectors, m)?).next().map(key)
                ));
            }
            "querySelectorAll" => {
                return Ok(html
                    .select(cached_selector(selectors, m)?)
                    .map(key)
                    .collect());
            }
            "getElementById" => {
                let id = m["id"].as_str().ok_or("missing id")?;
                return Ok(json!(
                    html.tree
                        .nodes()
                        .filter_map(ElementRef::wrap)
                        .find(|el| el.value().id() == Some(id))
                        .map(key)
                ));
            }
            _ => {}
        }
        let index = m["key"].as_u64().ok_or("missing node key")? as usize;
        let node = ids
            .get(index)
            .and_then(|id| html.tree.get(*id))
            .ok_or("unknown DOM node")?;
        match action {
            "node_type" => {
                return Ok(json!(match node.value() {
                    Node::Text(_) => "text",
                    Node::Element(_) => "element",
                    Node::Comment(_) => "comment",
                    Node::Document => "document",
                    _ => "unknown",
                }));
            }
            "node_toElement" => return Ok(json!(ElementRef::wrap(node).map(key))),
            "node_text" => {
                return Ok(Value::String(match node.value() {
                    Node::Comment(c) => c.to_string(),
                    _ => node
                        .descendants()
                        .filter_map(|n| n.value().as_text())
                        .map(|s| &**s)
                        .collect::<String>(),
                }));
            }
            _ => {}
        }
        let el = ElementRef::wrap(node).ok_or("expected HTML element")?;
        Ok(match action {
            "dom_querySelector" => json!(el.select(cached_selector(selectors, m)?).next().map(key)),
            "dom_querySelectorAll" => el.select(cached_selector(selectors, m)?).map(key).collect(),
            "getText" => Value::String(el.text().collect()),
            "getAttributes" => Value::Object(
                el.value()
                    .attrs()
                    .map(|(k, v)| (k.to_owned(), json!(v)))
                    .collect(),
            ),
            "getChildren" => el.child_elements().map(key).collect(),
            "getNodes" => el.children().map(|n| keys[&n.id()]).collect(),
            "getInnerHTML" => Value::String(el.inner_html()),
            "getParent" => json!(el.parent().and_then(ElementRef::wrap).map(key)),
            "getClassNames" => el
                .value()
                .attr("class")
                .unwrap_or_default()
                .split_ascii_whitespace()
                .collect(),
            "getId" => json!(el.value().id()),
            "getLocalName" => json!(el.value().name()),
            "getPreviousSibling" => json!(el.prev_siblings().find_map(ElementRef::wrap).map(key)),
            "getNextSibling" => json!(el.next_siblings().find_map(ElementRef::wrap).map(key)),
            _ => return Err("unknown DOM operation"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selector_cache_is_shared_and_bounded() -> Result<()> {
        let mut cache = HashMap::new();
        for _ in 0..2 {
            cached_selector(&mut cache, &json!({"query":"div"}))?;
        }
        assert_eq!(cache.len(), 1);
        for i in 0..MAX_SELECTORS {
            cached_selector(&mut cache, &json!({"query":format!(".item{i}")}))?;
        }
        assert_eq!(cache.len(), 1);
        assert!(cached_selector(&mut cache, &json!({"query":"["})).is_err());
        Ok(())
    }

    #[test]
    fn byte_limits_evict_fifo_and_reject_oversized_replacements() -> Result<()> {
        let docs = documents_with_limits(8, 12);
        let parse = |key, data: &str| docs(&json!({"function":"parse","key":key,"data":data}));
        let exists = |key| docs(&json!({"function":"querySelector","key":key,"query":"p"})).is_ok();
        parse(1, "<p>")?;
        parse(2, "<p>字")?;
        assert!(parse(1, "<p>字字").is_err());
        assert!(exists(1));
        parse(3, "<p>ok")?;
        assert!(!exists(1) && exists(2) && exists(3));
        parse(2, "<p>")?;
        parse(4, "<p>")?;
        assert!(exists(2) && exists(3) && exists(4));
        Ok(())
    }

    #[test]
    fn oldest_document_is_evicted() -> Result<()> {
        let docs = documents();
        for key in 0..=MAX_DOCUMENTS {
            docs(&json!({"function":"parse","key":key,"data":"<div/>"}))?;
        }
        assert!(docs(&json!({"function":"querySelector","key":0,"query":"div"})).is_err());
        assert!(docs(&json!({"function":"querySelector","key":1,"query":"div"}))?.is_number());
        Ok(())
    }

    #[test]
    fn dom() -> Result<()> {
        let docs = documents();
        docs(
            &json!({"function":"parse","key":1,"data":"<div id='a'><b data-n='3'>字</b> text<i>y</i></div>"}),
        )?;
        let root = docs(&json!({"function":"querySelector","key":1,"query":"#a"}))?;
        let b = docs(&json!({"function":"dom_querySelector","doc":1,"key":root,"query":"b"}))?;
        let call = |key: &Value, f: &str| docs(&json!({"function":f,"doc":1,"key":key}));
        assert_eq!(call(&b, "getAttributes")?["data-n"], "3");
        let next = call(&b, "getNextSibling")?;
        assert_eq!(call(&next, "getPreviousSibling")?, b);
        let nodes = call(&root, "getNodes")?;
        assert_eq!(call(&nodes[1], "node_type")?, "text");
        assert_eq!(call(&nodes[1], "node_text")?, " text");
        assert_eq!(call(&nodes[0], "node_toElement")?, b);
        assert_eq!(call(&root, "getText")?, "字 texty");
        docs(&json!({"function":"dispose","key":1}))?;
        assert!(docs(&json!({"function":"getText","doc":1,"key":root})).is_err());
        Ok(())
    }
}
