use scraper::{ElementRef, Html, Node, Selector};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};

type Result<T> = std::result::Result<T, &'static str>;
type Query = Box<dyn Fn(&Value) -> Result<Value>>;
const MAX_DOCUMENTS: usize = 64;

#[derive(Default)]
pub struct Documents(VecDeque<(u64, Query)>);

impl Documents {
    pub fn call(&mut self, m: &Value) -> Result<Value> {
        let doc = m
            .get("doc")
            .unwrap_or(&m["key"])
            .as_u64()
            .ok_or("missing document key")?;
        match m["function"].as_str() {
            Some("parse") => {
                let html = m["data"].as_str().ok_or("missing HTML")?;
                self.0.retain(|(id, _)| *id != doc);
                if self.0.len() >= MAX_DOCUMENTS {
                    self.0.pop_front();
                }
                self.0.push_back((doc, document(html)));
                Ok(Value::Null)
            }
            Some("dispose") => {
                self.0.retain(|(id, _)| *id != doc);
                Ok(Value::Null)
            }
            _ => {
                let (_, query) = self
                    .0
                    .iter()
                    .find(|(id, _)| *id == doc)
                    .ok_or("document disposed")?;
                query(m)
            }
        }
    }
}

// Keep scraper's opaque tree IDs inside the closure. Both directions are O(1)
// and every query returns the same handle for a given DOM node.
fn document(input: &str) -> Query {
    let html = Html::parse_document(input);
    let ids: Vec<_> = html.tree.nodes().map(|node| node.id()).collect();
    let keys: HashMap<_, _> = ids
        .iter()
        .copied()
        .enumerate()
        .map(|(i, id)| (id, i))
        .collect();
    Box::new(move |m| {
        let action = m["function"].as_str().ok_or("missing DOM operation")?;
        let key = |el: ElementRef<'_>| keys[&el.id()];
        let selector = || {
            Selector::parse(m["query"].as_str().ok_or("missing selector")?)
                .map_err(|_| "invalid selector")
        };
        match action {
            "querySelector" => return Ok(json!(html.select(&selector()?).next().map(key))),
            "querySelectorAll" => {
                return Ok(json!(
                    html.select(&selector()?).map(key).collect::<Vec<_>>()
                ));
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
                return Ok(json!(match node.value() {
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
            "dom_querySelector" => json!(el.select(&selector()?).next().map(key)),
            "dom_querySelectorAll" => json!(el.select(&selector()?).map(key).collect::<Vec<_>>()),
            "getText" => json!(el.text().collect::<String>()),
            "getAttributes" => Value::Object(
                el.value()
                    .attrs()
                    .map(|(k, v)| (k.to_owned(), json!(v)))
                    .collect(),
            ),
            "getChildren" => json!(el.child_elements().map(key).collect::<Vec<_>>()),
            "getNodes" => json!(el.children().map(|n| keys[&n.id()]).collect::<Vec<_>>()),
            "getInnerHTML" => json!(el.inner_html()),
            "getParent" => json!(el.parent().and_then(ElementRef::wrap).map(key)),
            "getClassNames" => json!(
                el.value()
                    .attr("class")
                    .unwrap_or_default()
                    .split_ascii_whitespace()
                    .collect::<Vec<_>>()
            ),
            "getId" => json!(el.value().id()),
            "getLocalName" => json!(el.value().name()),
            "getPreviousSibling" => json!(el.prev_siblings().find_map(ElementRef::wrap).map(key)),
            "getNextSibling" => json!(el.next_siblings().find_map(ElementRef::wrap).map(key)),
            _ => return Err("unknown DOM operation"),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oldest_document_is_evicted() -> Result<()> {
        let mut docs = Documents::default();
        for key in 0..=MAX_DOCUMENTS {
            docs.call(&json!({"function":"parse","key":key,"data":"<div/>"}))?;
        }
        assert!(
            docs.call(&json!({"function":"querySelector","key":0,"query":"div"}))
                .is_err()
        );
        assert!(
            docs.call(&json!({"function":"querySelector","key":1,"query":"div"}))?
                .is_number()
        );
        Ok(())
    }

    #[test]
    fn dom() -> Result<()> {
        let mut docs = Documents::default();
        docs.call(&json!({"function":"parse","key":1,"data":"<div id='a'><b data-n='3'>字</b> text<i>y</i></div>"}))?;
        let root = docs.call(&json!({"function":"querySelector","key":1,"query":"#a"}))?;
        let b =
            docs.call(&json!({"function":"dom_querySelector","doc":1,"key":root,"query":"b"}))?;
        let mut call = |key: &Value, f: &str| docs.call(&json!({"function":f,"doc":1,"key":key}));
        assert_eq!(call(&b, "getAttributes")?["data-n"], "3");
        let next = call(&b, "getNextSibling")?;
        assert_eq!(call(&next, "getPreviousSibling")?, b);
        let nodes = call(&root, "getNodes")?;
        assert_eq!(call(&nodes[1], "node_type")?, "text");
        assert_eq!(call(&nodes[1], "node_text")?, " text");
        assert_eq!(call(&nodes[0], "node_toElement")?, b);
        assert_eq!(call(&root, "getText")?, "字 texty");
        docs.call(&json!({"function":"dispose","key":1}))?;
        assert!(
            docs.call(&json!({"function":"getText","doc":1,"key":root}))
                .is_err()
        );
        Ok(())
    }
}
