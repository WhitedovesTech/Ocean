//! Markdown written as Jira's rich text (`markdownToAdf`). Only nodes Jira's
//! schema accepts where Markdown put them, since Jira refuses a whole document
//! over one bad node.

use std::collections::HashMap;

use markdown::mdast::{self, Node};
use serde_json::{Value, json};

use super::{number, parse::parse};

/// The nodes `from_markdown` cannot write, so rewriting a text would drop them.
const UNWRITABLE: [&str; 18] = [
    "media",
    "mediaSingle",
    "mediaGroup",
    "mediaInline",
    "extension",
    "bodiedExtension",
    "inlineExtension",
    "layoutSection",
    "decisionList",
    "mention",
    "emoji",
    "status",
    "date",
    "expand",
    "nestedExpand",
    "panel",
    "inlineCard",
    "blockCard",
];
const WRITABLE_MARKS: [&str; 5] = ["link", "code", "strong", "em", "strike"];

fn is_node(value: &Value) -> bool {
    value["type"].is_string()
}

fn children(node: &Value) -> Vec<&Value> {
    node["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|child| is_node(child))
        .collect()
}

/// Whether writing a description back from its Markdown would lose some of it.
pub(crate) fn has_unwritable_content(node: &Value) -> bool {
    if !is_node(node) {
        return false;
    }
    let kind = node["type"].as_str().unwrap_or_default();
    let spans = |name: &str| number(node, name).is_some_and(|span| span > 1.0);
    let inner = children(node);
    // Markdown tables write the first row as headers and every later one as data.
    let odd_header = kind == "table"
        && inner.iter().enumerate().any(|(index, row)| {
            let wanted = if index == 0 {
                "tableHeader"
            } else {
                "tableCell"
            };
            children(row).iter().any(|cell| cell["type"] != wanted)
        });
    // A table cell is written back as one paragraph, its line breaks as spaces.
    let full_cell = matches!(kind, "tableCell" | "tableHeader")
        && (inner.len() > 1
            || inner.iter().any(|child| child["type"] != "paragraph")
            || inner.iter().any(|child| {
                children(child)
                    .iter()
                    .any(|leaf| leaf["type"] == "hardBreak")
            }));
    // A checklist is written back flat, so one nested in another would be lost.
    let nested_tasks = kind == "taskList" && inner.iter().any(|child| child["type"] == "taskList");
    let odd_mark = node["marks"].as_array().into_iter().flatten().any(|mark| {
        !mark["type"]
            .as_str()
            .is_some_and(|mark| WRITABLE_MARKS.contains(&mark))
    });
    UNWRITABLE.contains(&kind)
        || kind == "embedCard"
        || spans("colspan")
        || spans("rowspan")
        || odd_header
        || full_cell
        || nested_tasks
        || odd_mark
        || inner.iter().any(|child| has_unwritable_content(child))
}

struct Writer<'a> {
    source: &'a str,
    /// The text came with `\r\n` line endings, which `source` is without.
    windows: bool,
    /// Link targets by identifier; the first definition of one wins.
    urls: HashMap<&'a str, &'a str>,
}

/// Jira takes one mark of each type, and code beside nothing but a link; the
/// outer mark wins.
fn text(value: &str, marks: &[Value]) -> Vec<Value> {
    if value.is_empty() {
        return Vec::new();
    }
    let code = marks.iter().any(|mark| mark["type"] == "code");
    let mut kept: Vec<&Value> = Vec::new();
    for mark in marks {
        let repeated = kept.iter().any(|other| other["type"] == mark["type"]);
        let allowed = !code || mark["type"] == "code" || mark["type"] == "link";
        if !repeated && allowed {
            kept.push(mark);
        }
    }
    let mut node = json!({"type": "text", "text": value});
    if !kept.is_empty() {
        node["marks"] = json!(kept);
    }
    vec![node]
}

fn link(href: &str) -> Value {
    json!({"type": "link", "attrs": {"href": href}})
}

fn with(marks: &[Value], mark: Value) -> Vec<Value> {
    let mut marks = marks.to_vec();
    marks.push(mark);
    marks
}

fn collect<'a>(node: &'a Node, urls: &mut HashMap<&'a str, &'a str>) {
    if let Node::Definition(definition) = node {
        urls.entry(&definition.identifier)
            .or_insert(&definition.url);
    }
    for child in node.children().into_iter().flatten() {
        collect(child, urls);
    }
}

impl Writer<'_> {
    fn inlines(&self, nodes: &[Node], marks: &[Value]) -> Vec<Value> {
        nodes
            .iter()
            .flat_map(|node| self.inline(node, marks))
            .collect()
    }

    fn image(&self, alt: &str, url: &str, marks: &[Value]) -> Vec<Value> {
        let shown = if alt.is_empty() { url } else { alt };
        text(shown, &with(marks, link(url)))
    }

    fn inline(&self, node: &Node, marks: &[Value]) -> Vec<Value> {
        match node {
            Node::Text(found) => text(&found.value, marks),
            Node::Html(found) => text(&found.value, marks),
            Node::InlineCode(found) => text(&found.value, &with(marks, json!({"type": "code"}))),
            Node::Strong(found) => {
                self.inlines(&found.children, &with(marks, json!({"type": "strong"})))
            }
            Node::Emphasis(found) => {
                self.inlines(&found.children, &with(marks, json!({"type": "em"})))
            }
            Node::Delete(found) => {
                self.inlines(&found.children, &with(marks, json!({"type": "strike"})))
            }
            Node::Link(found) => self.inlines(&found.children, &with(marks, link(&found.url))),
            Node::LinkReference(found) => match self.urls.get(found.identifier.as_str()) {
                Some(url) => self.inlines(&found.children, &with(marks, link(url))),
                None => self.inlines(&found.children, marks),
            },
            Node::Image(found) => self.image(&found.alt, &found.url, marks),
            Node::ImageReference(found) => match self.urls.get(found.identifier.as_str()) {
                Some(url) => self.image(&found.alt, url, marks),
                None => Vec::new(),
            },
            Node::Break(_) => vec![json!({"type": "hardBreak"})],
            other => self.inlines(other.children().map_or(&[][..], Vec::as_slice), marks),
        }
    }

    fn paragraph(&self, nodes: &[Node], lead: &str) -> Value {
        let mut content = text(lead, &[]);
        content.extend(self.inlines(nodes, &[]));
        json!({"type": "paragraph", "content": content})
    }

    /// Where the node starts, counted as JavaScript counts a string: unique in
    /// the document, as Jira asks of task ids.
    fn local_id(&self, position: Option<&markdown::unist::Position>) -> String {
        let offset = position.map_or(0, |position| position.start.offset);
        let before = self.source.get(..offset).unwrap_or_default();
        let returns = if self.windows {
            before.matches('\n').count()
        } else {
            0
        };
        format!("task-{}", before.encode_utf16().count() + returns)
    }

    /// Every item a box with a single line of text: what a Jira task list holds.
    fn task_list(&self, list: &mdast::List) -> Option<Value> {
        if list.ordered || list.children.is_empty() {
            return None;
        }
        let items: Option<Vec<Value>> = list
            .children
            .iter()
            .map(|item| {
                let Node::ListItem(item) = item else {
                    return None;
                };
                let checked = item.checked?;
                let [Node::Paragraph(only)] = item.children.as_slice() else {
                    return None;
                };
                let state = if checked { "DONE" } else { "TODO" };
                let id = self.local_id(item.position.as_ref());
                Some(
                    json!({"type": "taskItem", "attrs": {"localId": id, "state": state},
                            "content": self.inlines(&only.children, &[])}),
                )
            })
            .collect();
        let id = self.local_id(list.position.as_ref());
        Some(json!({"type": "taskList", "attrs": {"localId": id}, "content": items?}))
    }

    fn list(&self, list: &mdast::List) -> Value {
        let items: Vec<Value> = list
            .children
            .iter()
            .map(|item| {
                let Node::ListItem(item) = item else {
                    return json!({"type": "listItem", "content": []});
                };
                // A box Jira's task nodes cannot hold stays as text.
                let lead = match item.checked {
                    None => "",
                    Some(true) => "[x] ",
                    Some(false) => "[ ] ",
                };
                let mut body = Vec::new();
                let rest = match item.children.split_first() {
                    Some((Node::Paragraph(first), rest)) => {
                        body.push(self.paragraph(&first.children, lead));
                        rest
                    }
                    _ => {
                        body.push(json!({"type": "paragraph", "content": text(lead, &[])}));
                        item.children.as_slice()
                    }
                };
                body.extend(self.blocks(rest, true));
                json!({"type": "listItem", "content": body})
            })
            .collect();
        let kind = if list.ordered {
            "orderedList"
        } else {
            "bulletList"
        };
        let mut node = json!({"type": kind, "content": items});
        if list.ordered
            && let Some(start) = list.start
            && start != 1
        {
            node["attrs"] = json!({ "order": start });
        }
        node
    }

    fn table(&self, table: &mdast::Table, nested: bool) -> Vec<Value> {
        let cells = |index: usize, row: &Node| -> Vec<Value> {
            let kind = if index == 0 {
                "tableHeader"
            } else {
                "tableCell"
            };
            row.children()
                .into_iter()
                .flatten()
                .map(|cell| {
                    let inner = cell.children().map_or(&[][..], Vec::as_slice);
                    json!({"type": kind, "content": [self.paragraph(inner, "")]})
                })
                .collect()
        };
        let rows = table.children.iter().enumerate();
        if nested {
            return rows
                .flat_map(|(index, row)| cells(index, row))
                .map(|mut cell| cell["content"][0].take())
                .collect();
        }
        let rows: Vec<Value> = rows
            .map(|(index, row)| json!({"type": "tableRow", "content": cells(index, row)}))
            .collect();
        vec![json!({"type": "table", "content": rows})]
    }

    fn blocks(&self, nodes: &[Node], nested: bool) -> Vec<Value> {
        nodes
            .iter()
            .flat_map(|node| self.block(node, nested))
            .collect()
    }

    /// `nested` is inside a list item or quote, where Jira takes only text,
    /// lists and code.
    fn block(&self, node: &Node, nested: bool) -> Vec<Value> {
        match node {
            Node::Paragraph(found) => vec![self.paragraph(&found.children, "")],
            Node::Heading(found) => {
                let mut paragraph = self.paragraph(&found.children, "");
                if !nested {
                    paragraph["type"] = json!("heading");
                    paragraph["attrs"] = json!({"level": found.depth});
                }
                vec![paragraph]
            }
            Node::Code(found) => {
                let mut block = json!({"type": "codeBlock", "content": text(&found.value, &[])});
                if let Some(lang) = found.lang.as_deref().filter(|lang| !lang.is_empty()) {
                    block["attrs"] = json!({ "language": lang });
                }
                vec![block]
            }
            Node::ThematicBreak(_) if nested => Vec::new(),
            Node::ThematicBreak(_) => vec![json!({"type": "rule"})],
            Node::Blockquote(found) => {
                let content = self.blocks(&found.children, true);
                if nested {
                    content
                } else {
                    vec![json!({"type": "blockquote", "content": content})]
                }
            }
            Node::List(found) => {
                let tasks = (!nested).then(|| self.task_list(found)).flatten();
                vec![tasks.unwrap_or_else(|| self.list(found))]
            }
            Node::Table(found) => self.table(found, nested),
            Node::Html(found) => {
                vec![json!({"type": "paragraph", "content": text(&found.value, &[])})]
            }
            other => self.blocks(other.children().map_or(&[][..], Vec::as_slice), nested),
        }
    }
}

pub(crate) fn from_markdown(source: &str) -> Value {
    // The parser skips a byte order mark; offsets are counted after it.
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    // The parser misreads an address at the end of a Windows line, so a text of
    // only such lines is read without its returns.
    let lines = source.matches('\n').count();
    let windows = lines > 0 && source.matches("\r\n").count() == lines;
    let plain = windows.then(|| source.replace("\r\n", "\n"));
    let source = plain.as_deref().unwrap_or(source);
    let root = parse(source, windows);
    let mut writer = Writer {
        source,
        windows,
        urls: HashMap::new(),
    };
    let content = root.as_ref().map_or_else(Vec::new, |root| {
        collect(root, &mut writer.urls);
        writer.blocks(root.children().map_or(&[][..], Vec::as_slice), false)
    });
    json!({"version": 1, "type": "doc", "content": content})
}
