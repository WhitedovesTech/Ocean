//! Jira's rich text (Atlassian Document Format) read as the Markdown every
//! client shows, and written back from it (`adf.ts`). Reading keeps what
//! Markdown can say and names the rest.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::time;

mod parse;
mod write;

pub(crate) use write::{from_markdown, has_unwritable_content};

const ATTACHMENT: &str = "_(attachment, open in Jira to view)_";

fn pattern(source: &str) -> Regex {
    Regex::new(source).unwrap_or_else(|error| unreachable!("{error}"))
}

static WORD: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[\p{L}\p{N}]$"));
static LINE_MARK: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^([ \t]*)([#>+=-])"));
static LINE_NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^([ \t]*\d+)([.)])"));

fn children(node: &Value) -> impl Iterator<Item = &Value> {
    node["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|child| child["type"].is_string())
}

fn attr<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node["attrs"][key]
        .as_str()
        .filter(|value| !value.is_empty())
}

/// An attribute as JavaScript's `Number` reads it.
fn number(node: &Value, key: &str) -> Option<f64> {
    match node["attrs"].get(key)? {
        Value::Null => Some(0.0),
        Value::Bool(value) => Some(f64::from(u8::from(*value))),
        Value::Number(value) => value.as_f64(),
        Value::String(value) if value.trim().is_empty() => Some(0.0),
        Value::String(value) => value.trim().parse().ok(),
        _ => None,
    }
    .filter(|value: &f64| value.is_finite())
}

/// Jira's literal characters that Markdown would read as syntax; `_` inside a
/// word is inert.
fn escape(text: &str) -> String {
    let word = |c: Option<char>| c.is_some_and(|c| WORD.is_match(c.encode_utf8(&mut [0; 4])));
    let mut out = String::with_capacity(text.len());
    let mut previous = None;
    let mut characters = text.chars().peekable();
    while let Some(c) = characters.next() {
        let inert = word(previous) && word(characters.peek().copied());
        if "\\`*~[]<&".contains(c) || (c == '_' && !inert) {
            out.push('\\');
        }
        out.push(c);
        previous = Some(c);
    }
    out
}

/// Line openers that would make a paragraph a heading, quote, list or underline.
fn escape_line_starts(text: &str) -> String {
    let marked = LINE_MARK.replace_all(text, "${1}\\${2}");
    LINE_NUMBER.replace_all(&marked, "${1}\\${2}").into_owned()
}

/// A backtick run longer than any inside `code`, so it cannot close its fence.
fn fence(code: &str, least: usize) -> String {
    let longest = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(if longest == 0 {
        least
    } else {
        least.max(longest + 1)
    })
}

fn code_span(code: &str) -> String {
    let spaced = code.len() >= 3
        && code.starts_with(' ')
        && code.ends_with(' ')
        && code.chars().any(|c| c != ' ');
    let pad = if code.starts_with('`') || code.ends_with('`') || spaced {
        " "
    } else {
        ""
    };
    let ticks = fence(code, 1);
    format!("{ticks}{pad}{code}{pad}{ticks}")
}

fn backslashed(text: &str, these: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if these.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A link destination Markdown reads back whole.
fn linked(text: String, marks: &[Value]) -> String {
    let href = marks
        .iter()
        .find(|mark| mark["type"] == "link")
        .and_then(|mark| mark["attrs"]["href"].as_str());
    let Some(href) = href else { return text };
    if href.chars().any(char::is_whitespace) {
        format!("[{text}](<{}>)", backslashed(href, "\\<>"))
    } else {
        format!("[{text}]({})", backslashed(href, "\\()"))
    }
}

fn text(node: &Value) -> String {
    let marks = node["marks"].as_array().map_or(&[][..], Vec::as_slice);
    let marked = |kind: &str| marks.iter().any(|mark| mark["type"] == kind);
    let raw = node["text"].as_str().unwrap_or_default();
    if marked("code") {
        return linked(code_span(raw), marks);
    }
    // A delimiter beside whitespace does not close, so edge spaces stay outside.
    let core = raw.trim();
    if core.is_empty() {
        return raw.to_string();
    }
    let before = &raw[..raw.len() - raw.trim_start().len()];
    let after = &raw[raw.trim_end().len()..];
    let mut out = escape(core);
    for mark in marks {
        match mark["type"].as_str() {
            Some("strong") => out = format!("**{out}**"),
            Some("em") => out = format!("*{out}*"),
            Some("strike") => out = format!("~~{out}~~"),
            _ => {}
        }
    }
    format!("{before}{}{after}", linked(out, marks))
}

fn inline(node: &Value) -> String {
    let named = |key| attr(node, key).map(str::to_string);
    match node["type"].as_str().unwrap_or_default() {
        "text" => text(node),
        "hardBreak" => "\\\n".into(),
        "mention" => named("text").unwrap_or_else(|| "@someone".into()),
        "emoji" => named("text")
            .or_else(|| named("shortName"))
            .unwrap_or_default(),
        "inlineCard" => named("url").unwrap_or_default(),
        "status" => named("text").unwrap_or_default(),
        "date" => number(node, "timestamp")
            .filter(|at| *at >= 0.0 && *at < 2.5e14)
            .map(|at| {
                let iso = time::format_iso_utc((at / 1000.0) as u64, 0);
                iso.split('T').next().unwrap_or_default().to_string()
            })
            .unwrap_or_default(),
        "mediaInline" => ATTACHMENT.into(),
        _ => inlines(node),
    }
}

fn inlines(node: &Value) -> String {
    children(node).map(inline).collect()
}

fn indent(text: &str, prefix: &str) -> String {
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                prefix.trim_end().to_string()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect();
    lines.join("\n")
}

fn list(node: &Value, marker: impl Fn(usize) -> String) -> String {
    let items: Vec<String> = children(node)
        .enumerate()
        .map(|(index, item)| {
            let lead = marker(index);
            // Paragraphs keep a blank line between them, or they read back as
            // one; so does a nested ordered list not starting at 1.
            let parts: Vec<&Value> = children(item).collect();
            let mut body = String::new();
            for (at, child) in parts.iter().enumerate() {
                body.push_str(&block(child));
                let Some(next) = parts.get(at + 1) else {
                    continue;
                };
                let later = number(next, "order").is_some_and(|order| order != 0.0 && order != 1.0);
                let loose = next["type"] == "paragraph" || (next["type"] == "orderedList" && later);
                body.push_str(if loose { "\n\n" } else { "\n" });
            }
            let indented = indent(&body, &" ".repeat(lead.len()));
            format!("{lead}{}", indented.get(lead.len()..).unwrap_or_default())
        })
        .collect();
    items.join("\n")
}

fn table(node: &Value) -> String {
    let rows: Vec<Vec<String>> = children(node)
        .map(|row| {
            children(row)
                .map(|cell| {
                    blocks(cell, " ")
                        .replace("\\\n", " ")
                        .replace('\n', " ")
                        .replace('|', "\\|")
                })
                .collect()
        })
        .collect();
    // Merged cells leave rows of different lengths; the widest sets the count.
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let Some((head, rest)) = rows.split_first().filter(|_| width > 0) else {
        return String::new();
    };
    let line = |cells: &[String]| {
        let mut cells = cells.to_vec();
        cells.resize(width, String::new());
        format!("| {} |", cells.join(" | "))
    };
    let mut lines = vec![line(head), line(&vec!["---".to_string(); width])];
    lines.extend(rest.iter().map(|row| line(row)));
    lines.join("\n")
}

fn block(node: &Value) -> String {
    let ordinal = |key| {
        number(node, key)
            .filter(|value| *value != 0.0)
            .unwrap_or(1.0)
    };
    match node["type"].as_str().unwrap_or_default() {
        "paragraph" => escape_line_starts(&inlines(node)),
        "heading" => {
            let level = ordinal("level").clamp(1.0, 6.0) as usize;
            let words = inlines(node);
            // A trailing `#` would read as the heading's closing sequence.
            let open = words.trim_end_matches('#');
            let closing = if open.len() < words.len() {
                format!("\\{}", &words[open.len()..])
            } else {
                String::new()
            };
            format!("{} {open}{closing}", "#".repeat(level))
        }
        "bulletList" => list(node, |_| "- ".into()),
        "orderedList" => {
            let start = ordinal("order");
            list(node, |index| format!("{}. ", start + index as f64))
        }
        "taskList" => {
            let items: Vec<String> = children(node)
                .map(|item| {
                    let mark = if item["attrs"]["state"] == "DONE" {
                        "x"
                    } else {
                        " "
                    };
                    format!("- [{mark}] {}", inlines(item))
                })
                .collect();
            items.join("\n")
        }
        "codeBlock" => {
            let code: String = children(node)
                .map(|child| child["text"].as_str().unwrap_or_default())
                .collect();
            let ticks = fence(&code, 3);
            let language = attr(node, "language").unwrap_or_default();
            format!("{ticks}{language}\n{code}\n{ticks}")
        }
        "blockquote" | "panel" => indent(&blocks(node, "\n\n"), "> "),
        "rule" => "---".into(),
        "expand" | "nestedExpand" => {
            let title = attr(node, "title").map(|title| format!("**{title}**"));
            let parts: Vec<String> = title.into_iter().chain([blocks(node, "\n\n")]).collect();
            parts.join("\n\n")
        }
        "table" => table(node),
        "mediaSingle" | "mediaGroup" => ATTACHMENT.into(),
        "blockCard" | "embedCard" => attr(node, "url").unwrap_or_default().into(),
        _ if node.get("content").is_none() => inline(node),
        _ => blocks(node, "\n\n"),
    }
}

fn blocks(node: &Value, separator: &str) -> String {
    let parts: Vec<String> = children(node)
        .map(block)
        .filter(|text| !text.is_empty())
        .collect();
    parts.join(separator)
}

/// Markdown for a description or comment; empty for none.
pub(crate) fn to_markdown(document: &Value) -> String {
    match document {
        Value::String(text) => text.clone(),
        _ if document["type"].is_string() => blocks(document, "\n\n"),
        _ => String::new(),
    }
}
