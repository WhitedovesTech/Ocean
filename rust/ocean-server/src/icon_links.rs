//! The icons a page or route declares, read the way Node's
//! `ProjectFaviconResolver` reads them.

/// The paths a source file names as its icon, in the order Node tries them.
pub(crate) fn icon_hrefs(text: &str, html: bool) -> Vec<String> {
    let masked;
    let source = if html {
        text
    } else {
        masked = mask_js_comments(text);
        &masked
    };
    let chars: Vec<char> = source.chars().collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if let Some(end) = comment_end(&chars, index) {
            index = end;
        } else if let Some(end) = link_end(&chars, index) {
            found.extend(link_href(&chars[index + 5..end], html));
            index = end;
        } else {
            index += 1;
        }
    }
    found.extend(source.split('}').filter_map(object_href));
    found
}

/// The space characters of HTML's attribute syntax.
fn is_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{c}' | '\r' | ' ')
}

fn starts_with(chars: &[char], at: usize, word: &str) -> bool {
    word.chars().enumerate().all(|(offset, expected)| {
        chars
            .get(at + offset)
            .is_some_and(|c| c.eq_ignore_ascii_case(&expected))
    })
}

fn find(chars: &[char], from: usize, wanted: char) -> Option<usize> {
    (from..chars.len()).find(|&index| chars[index] == wanted)
}

/// The end of the comment opening here; it hides the links inside, as in a browser.
fn comment_end(chars: &[char], at: usize) -> Option<usize> {
    if !starts_with(chars, at, "<!--") {
        return None;
    }
    let body = at + 4;
    if starts_with(chars, body, ">") {
        return Some(body + 1);
    }
    if starts_with(chars, body, "->") {
        return Some(body + 2);
    }
    for index in body..chars.len() {
        if starts_with(chars, index, "-->") {
            return Some(index + 3);
        }
        if starts_with(chars, index, "--!>") {
            return Some(index + 4);
        }
    }
    Some(chars.len())
}

/// The end of a `<link …>` tag opening here. A quote opens a value only right after `=`.
fn link_end(chars: &[char], at: usize) -> Option<usize> {
    if !starts_with(chars, at, "<link")
        || chars
            .get(at + 5)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
    {
        return None;
    }
    let mut index = at + 5;
    while index < chars.len() {
        match chars[index] {
            '>' => return Some(index + 1),
            '<' => return None,
            '=' => {
                index += 1;
                let mut value = index;
                while chars.get(value).is_some_and(|c| is_space(*c)) {
                    value += 1;
                }
                if let Some(&quote @ ('"' | '\'')) = chars.get(value)
                    && let Some(close) = find(chars, value + 1, quote)
                {
                    index = close + 1;
                }
            }
            _ => index += 1,
        }
    }
    None
}

struct Attribute {
    value: String,
    quoted: bool,
}

/// The icon path of one tag, given everything after `<link`.
fn link_href(tag: &[char], html: bool) -> Option<String> {
    let in_name = |c: char| !is_space(c) && !matches!(c, '"' | '\'' | '<' | '>' | '/' | '=');
    let mut rel = None;
    let mut href = None;
    let mut index = 0;
    while index < tag.len() {
        if !in_name(tag[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < tag.len() && in_name(tag[index]) {
            index += 1;
        }
        let name: String = tag[start..index].iter().collect::<String>().to_lowercase();
        let (value, end) = attribute_value(tag, index);
        index = end;
        let slot = match name.as_str() {
            "rel" => &mut rel,
            "href" => &mut href,
            _ => continue,
        };
        // The first occurrence wins.
        if slot.is_none() {
            *slot = Some(value);
        }
    }
    let rel = rel?;
    let rel = if html {
        decode_entities(&rel.value, true)
    } else {
        rel.value
    };
    if !rel
        .to_lowercase()
        .split(is_space)
        .any(|token| token == "icon")
    {
        return None;
    }
    let href = href?;
    // An unquoted `{...}` is a JSX expression, not a path.
    if !href.quoted && href.value.starts_with('{') {
        return None;
    }
    let decoded = decode_entities(&href.value, html);
    let path = decoded.split(['?', '#']).next().unwrap_or_default();
    (!path.is_empty()).then(|| path.to_string())
}

/// The value written after an attribute's name, and where reading goes on.
fn attribute_value(tag: &[char], name_end: usize) -> (Attribute, usize) {
    let missing = (
        Attribute {
            value: String::new(),
            quoted: false,
        },
        name_end,
    );
    let skip = |mut index: usize| {
        while tag.get(index).is_some_and(|c| is_space(*c)) {
            index += 1;
        }
        index
    };
    let equals = skip(name_end);
    if tag.get(equals) != Some(&'=') {
        return missing;
    }
    let start = skip(equals + 1);
    if let Some(&quote @ ('"' | '\'')) = tag.get(start)
        && let Some(close) = find(tag, start + 1, quote)
    {
        let value = tag[start + 1..close].iter().collect();
        return (
            Attribute {
                value,
                quoted: true,
            },
            close + 1,
        );
    }
    let mut end = start;
    while tag.get(end).is_some_and(|c| !is_space(*c) && *c != '>') {
        end += 1;
    }
    if end == start {
        return missing;
    }
    let value = tag[start..end].iter().collect();
    (
        Attribute {
            value,
            quoted: false,
        },
        end,
    )
}

/// Character references in an attribute. Numbers and the few names a path uses;
/// any other name stays as written.
fn decode_entities(value: &str, html: bool) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < chars.len() {
        match (chars[index] == '&').then(|| reference(&chars, index, html)) {
            Some(Some((decoded, end))) => {
                out.push(decoded);
                index = end;
            }
            _ => {
                out.push(chars[index]);
                index += 1;
            }
        }
    }
    out
}

fn reference(chars: &[char], at: usize, html: bool) -> Option<(char, usize)> {
    let digits = |from: usize, radix: u32| {
        let end = (from..chars.len())
            .find(|&index| !chars[index].is_digit(radix))
            .unwrap_or(chars.len());
        (end > from).then(|| {
            let code = chars[from..end].iter().fold(0u32, |total, c| {
                total
                    .saturating_mul(radix)
                    .saturating_add(c.to_digit(radix).unwrap_or(0))
            });
            (code, end)
        })
    };
    if chars.get(at + 1) == Some(&'#') {
        let (code, end) = if starts_with(chars, at + 2, "x") {
            digits(at + 3, 16)?
        } else {
            digits(at + 2, 10)?
        };
        let end = end + usize::from(chars.get(end) == Some(&';'));
        let decoded = match code {
            0 => '\u{fffd}',
            0x80..=0x9f => windows_1252(code),
            _ => char::from_u32(code).unwrap_or('\u{fffd}'),
        };
        return Some((decoded, end));
    }
    if !chars.get(at + 1)?.is_ascii_alphabetic() {
        return None;
    }
    let mut end = at + 1;
    while chars.get(end).is_some_and(char::is_ascii_alphanumeric) {
        end += 1;
    }
    let name: String = chars[at + 1..end].iter().collect();
    let decoded = match name.as_str() {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => return None,
    };
    match chars.get(end) {
        Some(';') => Some((decoded, end + 1)),
        Some('=') => None,
        // HTML, unlike JSX, reads these old names without the `;`.
        _ => (html && name != "apos").then_some((decoded, end)),
    }
}

/// https://html.spec.whatwg.org/multipage/parsing.html#numeric-character-reference-end-state
fn windows_1252(code: u32) -> char {
    const TABLE: [u32; 32] = [
        0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039,
        0x152, 0x8d, 0x17d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
        0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178,
    ];
    TABLE
        .get((code - 0x80) as usize)
        .and_then(|&mapped| char::from_u32(mapped))
        .unwrap_or('\u{fffd}')
}

/// Where the value starts after `key:`, written bare or quoted, in an object.
fn keys<'a>(run: &'a [char], key: &'a str) -> impl Iterator<Item = usize> + 'a {
    (0..run.len()).filter_map(move |at| {
        let starts_entry = at == 0
            || run[at - 1].is_whitespace()
            || matches!(run[at - 1], ',' | '{')
            || (at >= 2 && run[at - 2] == '*' && run[at - 1] == '/');
        if !starts_entry {
            return None;
        }
        let mut index = match run[at] {
            quote @ ('"' | '\'') => (starts_with(run, at + 1, key)
                && run.get(at + 1 + key.len()) == Some(&quote))
            .then_some(at + key.len() + 2)?,
            _ => starts_with(run, at, key).then_some(at + key.len())?,
        };
        let skip = |mut index: usize| {
            while run.get(index).is_some_and(|c| c.is_whitespace()) {
                index += 1;
            }
            index
        };
        index = skip(index);
        (run.get(index) == Some(&':')).then(|| skip(index + 1))
    })
}

/// Whether the string opening at `at` holds the token `icon`.
fn names_icon(run: &[char], at: usize) -> bool {
    let Some(&quote @ ('"' | '\'')) = run.get(at) else {
        return false;
    };
    let close = find(run, at + 1, quote).unwrap_or(run.len());
    (at + 1..close).any(|index| {
        starts_with(run, index, "icon")
            && (index == at + 1 || is_space(run[index - 1]))
            && run
                .get(index + 4)
                .is_some_and(|c| is_space(*c) || *c == quote)
    })
}

/// The icon path of an object such as `{ rel: "icon", href: "/a.png" }`.
fn object_href(run: &str) -> Option<String> {
    let run: Vec<char> = run.chars().collect();
    if !keys(&run, "rel").any(|at| names_icon(&run, at)) {
        return None;
    }
    let (quote, href) = keys(&run, "href").find_map(|at| {
        let &quote @ ('"' | '\'') = run.get(at)? else {
            return None;
        };
        let mut index = at + 1;
        while let Some(&c) = run.get(index) {
            if c == '\\' {
                match run.get(index + 1) {
                    Some('?' | '#') | None => break,
                    Some(_) => index += 2,
                }
            } else if c == quote || c == '?' || c == '#' {
                break;
            } else {
                index += 1;
            }
        }
        (index > at + 1).then(|| (quote, run[at + 1..index].to_vec()))
    })?;
    let mut out = String::new();
    let mut chars = href.into_iter();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(next) if next == quote => out.push(next),
            Some(next) => out.extend(['\\', next]),
            None => out.push('\\'),
        }
    }
    Some(out)
}

enum Frame {
    Code { closes_on_brace: bool, depth: u32 },
    Template,
    Tag { closing: bool },
    Children,
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii()
}

/// After these words a `/` or `<` starts an operand; after any other it is an operator.
fn expects_operand(word: &str) -> bool {
    matches!(
        word,
        "await"
            | "case"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "in"
            | "instanceof"
            | "new"
            | "of"
            | "return"
            | "throw"
            | "typeof"
            | "void"
            | "yield"
    )
}

/// A fragment or element name; `<T,>`, `<T = X>` and `<T extends X>` open a
/// generic arrow instead.
fn opens_jsx(chars: &[char], at: usize) -> bool {
    if chars.get(at) != Some(&'<') {
        return false;
    }
    match chars.get(at + 1) {
        Some('>') => true,
        Some(&first) if first.is_ascii_alphabetic() || first == '_' || first == '$' => {
            let mut index = at + 2;
            while chars.get(index).is_some_and(|&c| {
                c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | ':' | '-')
            }) {
                index += 1;
            }
            while chars.get(index).is_some_and(|c| c.is_whitespace()) {
                index += 1;
            }
            let generic = matches!(chars.get(index), Some(',' | '='))
                || (chars
                    .get(index..index + 7)
                    .is_some_and(|word| word.iter().collect::<String>() == "extends")
                    && chars.get(index + 7).is_some_and(|c| c.is_whitespace()));
            !generic
        }
        _ => false,
    }
}

fn quoted_end(chars: &[char], start: usize, javascript: bool) -> usize {
    let quote = chars[start];
    let mut index = start + 1;
    while index < chars.len() {
        let c = chars[index];
        if c == quote {
            return index + 1;
        }
        if javascript && c == '\\' {
            index += 1;
        } else if javascript && c == '\n' {
            return index;
        }
        index += 1;
    }
    chars.len()
}

fn regex_end(chars: &[char], start: usize) -> Option<usize> {
    let mut in_class = false;
    let mut index = start + 1;
    while index < chars.len() {
        match chars[index] {
            '\n' => return None,
            '\\' => index += 1,
            '[' => in_class = true,
            ']' => in_class = false,
            '/' if !in_class => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

/// Replaces JS and JSX comments with a space, so a commented-out icon is not
/// read as declared. `//` and `/*` are ordinary text inside strings, templates,
/// regex literals and JSX text, so the scan tracks those.
fn mask_js_comments(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let length = chars.len();
    let mut kept = String::with_capacity(source.len());
    let mut kept_until = 0;
    let mut index = 0;
    let mut expression_next = true;
    let mut last_word: Option<String> = None;
    // One entry per open `(`: whether a statement, and so a regex, can follow it.
    let mut statement_heads: Vec<bool> = Vec::new();
    // A `/` that opened no regex on its line stops later ones there from rescanning it.
    let mut no_regex_before = 0;
    let mut stack = vec![Frame::Code {
        closes_on_brace: false,
        depth: 0,
    }];
    let expression = || Frame::Code {
        closes_on_brace: true,
        depth: 0,
    };
    macro_rules! skip_comment {
        () => {
            if chars[index] == '/' && matches!(chars.get(index + 1), Some('/' | '*')) {
                let line = chars[index + 1] == '/';
                let close = if line {
                    find(&chars, index, '\n')
                } else {
                    (index + 2..length)
                        .find(|&at| chars[at] == '*' && chars.get(at + 1) == Some(&'/'))
                };
                kept.extend(&chars[kept_until..index]);
                kept.push(' ');
                index = match close {
                    None => length,
                    Some(at) if line => at,
                    Some(at) => at + 2,
                };
                kept_until = index;
                continue;
            }
        };
    }

    while index < length {
        let c = chars[index];
        let Some(frame) = stack.last_mut() else {
            break;
        };
        match frame {
            Frame::Template => {
                if c == '`' {
                    stack.pop();
                    expression_next = false;
                } else if c == '$' && chars.get(index + 1) == Some(&'{') {
                    stack.push(expression());
                    expression_next = true;
                    index += 1;
                } else if c == '\\' {
                    index += 1;
                }
                index += 1;
            }
            Frame::Children => {
                if c == '{' {
                    stack.push(expression());
                    expression_next = true;
                } else if c == '<' {
                    let closing = chars.get(index + 1) == Some(&'/');
                    stack.push(Frame::Tag { closing });
                    if closing {
                        index += 1;
                    }
                }
                index += 1;
            }
            Frame::Tag { closing } => {
                let closing = *closing;
                skip_comment!();
                if c == '"' || c == '\'' {
                    index = quoted_end(&chars, index, false);
                    continue;
                }
                let self_closing = c == '/' && chars.get(index + 1) == Some(&'>');
                if c == '{' {
                    stack.push(expression());
                    expression_next = true;
                } else if self_closing || (c == '>' && closing) {
                    stack.pop();
                    if !self_closing && matches!(stack.last(), Some(Frame::Children)) {
                        stack.pop();
                    }
                    expression_next = false;
                    if self_closing {
                        index += 1;
                    }
                } else if c == '>' {
                    *frame = Frame::Children;
                }
                index += 1;
            }
            Frame::Code {
                closes_on_brace,
                depth,
            } => {
                skip_comment!();
                if c == '"' || c == '\'' {
                    index = quoted_end(&chars, index, true);
                    expression_next = false;
                    continue;
                }
                if is_word(c) {
                    let start = index;
                    while index < length && is_word(chars[index]) {
                        index += 1;
                    }
                    let member = start > 0 && chars[start - 1] == '.';
                    last_word = (!member).then(|| chars[start..index].iter().collect());
                    expression_next = last_word.as_deref().is_some_and(expects_operand);
                    continue;
                }
                if c == '/' && expression_next && index >= no_regex_before {
                    if let Some(end) = regex_end(&chars, index) {
                        index = end;
                        expression_next = false;
                        continue;
                    }
                    no_regex_before = find(&chars, index, '\n').unwrap_or(length);
                }
                if c == '`' {
                    stack.push(Frame::Template);
                } else if c == '<' && expression_next && opens_jsx(&chars, index) {
                    stack.push(Frame::Tag { closing: false });
                } else if c == '}' && *closes_on_brace && *depth == 0 {
                    stack.pop();
                    expression_next = false;
                } else if !c.is_whitespace() {
                    if c == '{' {
                        *depth += 1;
                    } else if c == '}' && *depth > 0 {
                        *depth -= 1;
                    } else if c == '(' {
                        statement_heads.push(matches!(
                            last_word.as_deref(),
                            Some("for" | "if" | "while" | "with")
                        ));
                    }
                    expression_next = if c == ')' {
                        statement_heads.pop().unwrap_or(false)
                    } else {
                        c != ']'
                    };
                    last_word = None;
                }
                index += 1;
            }
        }
    }
    kept.extend(chars.get(kept_until..).unwrap_or_default());
    kept
}
