//! Markdown read into the tree Node's parser (`remark-parse` with `remark-gfm`)
//! reads it into. The `markdown` crate is that parser's port; what follows
//! mends where the two part.

use std::{ops::Range, sync::LazyLock};

use markdown::{
    ParseOptions,
    mdast::{self, Node},
};
use regex::Regex;

fn pattern(source: &str) -> Regex {
    Regex::new(source).unwrap_or_else(|error| unreachable!("{error}"))
}

// `mdast-util-gfm-autolink-literal`'s two searches, with JavaScript's ASCII
// `\w` spelled out.
static ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"([Hh][Tt][Tt][Pp][Ss]?://|[Ww]{3})([-.0-9A-Za-z_]+)([^ \t\r\n]*)"));
static EMAIL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"([-.0-9A-Za-z_+]+)@([-0-9A-Za-z_]+(?:\.[-0-9A-Za-z_]+)+)"));
/// What JavaScript calls white space, punctuation or a symbol.
static BOUNDARY: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[\s\x{feff}\p{P}\p{S}]$"));

/// Where a text ends a word, so an address may start after it. Node looks at
/// one UTF-16 unit, so half of a wider character never counts.
fn after_boundary(text: &str, at: usize) -> bool {
    text[..at]
        .chars()
        .next_back()
        .is_none_or(|c| c <= '\u{ffff}' && BOUNDARY.is_match(c.encode_utf8(&mut [0; 4])))
}

fn text(value: impl Into<String>) -> Node {
    Node::Text(mdast::Text {
        value: value.into(),
        position: None,
    })
}

fn link(url: String, shown: &str) -> Node {
    Node::Link(mdast::Link {
        children: vec![text(shown)],
        position: None,
        url,
        title: None,
    })
}

/// Whether the last two labels of a domain could name a site.
fn domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    let fine = |label: &&str| {
        label.is_empty()
            || (!label.contains('_') && label.bytes().any(|b| b.is_ascii_alphanumeric()))
    };
    labels.len() >= 2 && labels.iter().rev().take(2).all(fine)
}

/// An address without the punctuation that ends a sentence around it; a closing
/// parenthesis stays while one is open.
fn split(url: &str) -> (String, &str) {
    let kept = url.trim_end_matches(|c| "!\"&'),.:;<>?]}".contains(c));
    let (mut kept, mut trail) = (kept.to_string(), &url[kept.len()..]);
    let open = kept.matches('(').count();
    let mut closed = kept.matches(')').count();
    while open > closed
        && let Some(at) = trail.find(')')
    {
        kept.push_str(&trail[..=at]);
        trail = &trail[at + 1..];
        closed += 1;
    }
    (kept, trail)
}

/// Runs `find` over a text, keeping what `replace` turns each match into.
fn replaced(
    value: &str,
    find: &Regex,
    replace: impl Fn(&regex::Captures<'_>) -> Option<Vec<Node>>,
) -> Vec<Node> {
    let mut nodes = Vec::new();
    let (mut taken, mut from) = (0, 0);
    while from <= value.len()
        && let Some(found) = find.captures_at(value, from)
    {
        let whole = found.get(0).map_or(0..0, |whole| whole.range());
        match replace(&found) {
            // A refused match is looked for again one character on.
            None => {
                let step = value[whole.start..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8);
                from = whole.start + step;
            }
            Some(made) => {
                if taken != whole.start {
                    nodes.push(text(&value[taken..whole.start]));
                }
                nodes.extend(made);
                taken = whole.end;
                from = whole.end;
            }
        }
    }
    if nodes.is_empty() {
        return vec![text(value)];
    }
    if taken < value.len() {
        nodes.push(text(&value[taken..]));
    }
    nodes
}

/// Addresses the parser left as words, as the second pass in Node finds them.
fn addresses(value: &str) -> Vec<Node> {
    let web = replaced(value, &ADDRESS, |found| {
        let start = found.get(0)?.start();
        if !after_boundary(value, start) {
            return None;
        }
        let (mut protocol, mut host) = (&found[1], found[2].to_string());
        let mut prefix = "";
        if protocol.starts_with(['w', 'W']) {
            // `www` is only an address before a dot, and is part of the domain.
            if !host.starts_with('.') {
                return None;
            }
            host = format!("{protocol}{host}");
            protocol = "";
            prefix = "http://";
        }
        if !domain(&host) {
            return None;
        }
        let written = format!("{host}{}", &found[3]);
        let (kept, trail) = split(&written);
        if kept.is_empty() {
            return None;
        }
        let mut made = vec![link(
            format!("{prefix}{protocol}{kept}"),
            &format!("{protocol}{kept}"),
        )];
        if !trail.is_empty() {
            made.push(text(trail));
        }
        Some(made)
    });
    web.into_iter()
        .flat_map(|node| {
            let Node::Text(words) = &node else {
                return vec![node];
            };
            replaced(&words.value, &EMAIL, |found| {
                let start = found.get(0)?.start();
                let slash = words.value[..start].ends_with('/');
                let label = &found[2];
                if !after_boundary(&words.value, start)
                    || slash
                    || label.ends_with(|c: char| c == '-' || c == '_' || c.is_ascii_digit())
                {
                    return None;
                }
                let address = found[0].to_string();
                Some(vec![link(format!("mailto:{address}"), &address)])
            })
        })
        .collect()
}

/// Whether a `[` before an address is still open. Node's parser then leaves the
/// address to the second pass.
fn bracket_open(source: &str) -> bool {
    let mut depth = 0_u32;
    let mut characters = source.chars().peekable();
    while let Some(c) = characters.next() {
        match c {
            '\\' => {
                characters.next();
            }
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth > 0
}

fn offsets(node: &Node) -> Option<Range<usize>> {
    node.position()
        .map(|position| position.start.offset..position.end.offset)
}

/// The words of a heading that the parser drops: a run of `#` among them that
/// is not the one closing the line.
fn heading_hashes(source: &str, heading: &mut mdast::Heading) {
    let Some(at) = heading.position.as_ref() else {
        return;
    };
    let line = source
        .get(at.start.offset..at.end.offset)
        .unwrap_or_default();
    if !line.starts_with('#') {
        return;
    }
    let after = line.trim_start_matches('#').trim_start_matches([' ', '\t']);
    let mut content = after.trim_end_matches([' ', '\t']);
    let unclosed = content.trim_end_matches('#');
    if unclosed.is_empty() || unclosed.ends_with([' ', '\t']) {
        content = unclosed.trim_end_matches([' ', '\t']);
    }
    let start = at.start.offset + (line.len() - after.len());
    let end = start + content.len();
    let first = heading.children.first().and_then(offsets);
    let last = heading.children.last().and_then(offsets);
    let (before, behind) = match (first, last) {
        (Some(first), Some(last)) => (
            source.get(start..first.start).unwrap_or_default(),
            source.get(last.end..end).unwrap_or_default(),
        ),
        _ => (content, ""),
    };
    if before.starts_with('#') {
        match heading.children.first_mut() {
            Some(Node::Text(words)) => words.value.insert_str(0, before),
            _ => heading.children.insert(0, text(before)),
        }
    }
    if behind.contains('#') {
        match heading.children.last_mut() {
            Some(Node::Text(words)) => words.value.push_str(behind),
            _ => heading.children.push(text(behind)),
        }
    }
}

/// One space or line ending at each end of inline code is padding. The parser
/// takes off only the spaces.
fn code_padding(source: &str, code: &mut mdast::InlineCode) {
    let written = code.position.as_ref().and_then(|at| {
        let whole = source.get(at.start.offset..at.end.offset)?;
        Some(whole.trim_matches('`'))
    });
    // Both ends spaces: already taken off.
    if written.is_some_and(|raw| raw.starts_with(' ') && raw.ends_with(' ')) {
        return;
    }
    let blank = |c: char| matches!(c, ' ' | '\r' | '\n');
    let value = &code.value;
    let inner = value
        .strip_prefix("\r\n")
        .or_else(|| value.strip_prefix(blank))
        .and_then(|rest| {
            rest.strip_suffix("\r\n")
                .or_else(|| rest.strip_suffix(blank))
        });
    if let Some(inner) = inner.filter(|_| !value.chars().all(blank)) {
        code.value = inner.to_string();
    }
}

/// A later line of a paragraph loses the white space it starts with; the parser
/// leaves a tab a list item only partly used.
fn line_starts(value: &mut String) {
    if !value.contains("\n ") && !value.contains("\n\t") {
        return;
    }
    let mut lines = value.split('\n');
    let mut mended = lines.next().unwrap_or_default().to_string();
    for line in lines {
        mended.push('\n');
        mended.push_str(line.trim_start_matches([' ', '\t']));
    }
    *value = mended;
}

/// A list and its items start at their marker, not the white space before it.
fn marker(source: &str, position: Option<&mut markdown::unist::Position>) {
    if let Some(position) = position {
        let rest = source.get(position.start.offset..).unwrap_or_default();
        position.start.offset += rest.len() - rest.trim_start_matches([' ', '\t']).len();
    }
}

/// Whether the parser made a link from an address written in the open, inside
/// a bracket Node's parser was still holding.
fn held(source: &str, node: &Node, block: usize) -> bool {
    let block = match node {
        Node::Paragraph(_) | Node::Heading(_) | Node::TableCell(_) => {
            offsets(node).map_or(block, |at| at.start)
        }
        _ => block,
    };
    if let Node::Link(_) = node
        && let Some(at) = offsets(node)
        && !source
            .get(at.start..)
            .unwrap_or_default()
            .starts_with(['[', '<'])
        && bracket_open(source.get(block..at.start).unwrap_or_default())
    {
        return true;
    }
    node.children()
        .into_iter()
        .flatten()
        .any(|child| held(source, child, block))
}

struct Mend<'a> {
    source: &'a str,
}

impl Mend<'_> {
    /// `linked` is whether a link already holds these.
    fn children(&self, nodes: &mut Vec<Node>, linked: bool) {
        for node in nodes.iter_mut() {
            self.node(node, linked);
        }
        if !linked {
            *nodes = nodes
                .drain(..)
                .flat_map(|node| match node {
                    Node::Text(words) => addresses(&words.value),
                    other => vec![other],
                })
                .collect();
        }
    }

    fn node(&self, node: &mut Node, linked: bool) {
        match node {
            Node::Text(words) => line_starts(&mut words.value),
            Node::InlineCode(code) => code_padding(self.source, code),
            Node::Heading(heading) => heading_hashes(self.source, heading),
            Node::List(list) => marker(self.source, list.position.as_mut()),
            Node::ListItem(item) => marker(self.source, item.position.as_mut()),
            _ => {}
        }
        let linked = linked || matches!(node, Node::Link(_) | Node::LinkReference(_));
        if let Some(children) = node.children_mut() {
            self.children(children, linked);
        }
    }
}

/// Puts Windows line endings back into the words read without them.
fn carriage_returns(node: &mut Node) {
    let value = match node {
        Node::Text(found) => Some(&mut found.value),
        Node::Code(found) => Some(&mut found.value),
        Node::InlineCode(found) => Some(&mut found.value),
        Node::Html(found) => Some(&mut found.value),
        _ => None,
    };
    if let Some(value) = value {
        *value = value.replace('\n', "\r\n");
    }
    for child in node.children_mut().into_iter().flatten() {
        carriage_returns(child);
    }
}

/// The tree of a text, or none where the parser gives up, which plain Markdown
/// never makes it do. `windows` asks for `\r\n` in its words; positions are
/// then those of `source`, which holds none.
pub(super) fn parse(source: &str, windows: bool) -> Option<Node> {
    let mut options = ParseOptions::gfm();
    let mut root = markdown::to_mdast(source, &options).ok()?;
    // Such a link has swallowed what Node reads as markup, so the text is read
    // again with every address left to the second pass.
    if held(source, &root, 0) {
        options.constructs.gfm_autolink_literal = false;
        root = markdown::to_mdast(source, &options).ok()?;
    }
    Mend { source }.node(&mut root, false);
    if windows {
        carriage_returns(&mut root);
    }
    Some(root)
}
