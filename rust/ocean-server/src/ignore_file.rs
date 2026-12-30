//! Node's `IgnorePatterns.ts`: gitignore syntax for `.ignore` files, which git
//! cannot evaluate. Patterns come from the repository, so each runs as a state
//! machine over the path: a backtracking regex stalls on `a*a*a*…b`.

use std::{collections::HashMap, fs, path::Path};

enum Token {
    Byte(u8),
    One,
    Class {
        negated: bool,
        ranges: Vec<(u8, u8)>,
    },
    Star,
    Any,
    /// A leading or inner `**` segment: nothing, or anything ending in `/`.
    Folders,
}

struct Pattern {
    basename_only: bool,
    tokens: Vec<Token>,
    negated: bool,
    folder_only: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Ignored,
    Included,
}

pub(crate) struct IgnoreFile(Vec<Pattern>);

fn named_class(name: &[u8]) -> Option<&'static [u8]> {
    Some(match name {
        b"alnum" => b"09AZaz",
        b"alpha" => b"AZaz",
        b"blank" => b"\t\t  ",
        b"cntrl" => b"\x00\x1f\x7f\x7f",
        b"digit" => b"09",
        b"graph" => b"!~",
        b"lower" => b"az",
        b"print" => b" ~",
        b"punct" => b"!/:@[`{~",
        b"space" => b"\t\n\r\r  ",
        b"upper" => b"AZ",
        b"xdigit" => b"09AFaf",
        _ => return None,
    })
}

/// A `[...]` starting at `start`, and where it ends.
fn parse_class(chars: &[u8], start: usize) -> Option<(Token, usize)> {
    let mut index = start + 1;
    let negated = matches!(chars.get(index), Some(b'!' | b'^'));
    index += usize::from(negated);
    let mut ranges = Vec::new();
    // Each `[:` reads up to the next `]`; reusing that place keeps this linear.
    let mut close: Option<usize> = None;
    let mut first = true;
    while index < chars.len() {
        let mut byte = chars[index];
        if byte == b']' && !first {
            return Some((Token::Class { negated, ranges }, index));
        }
        first = false;
        if byte == b'[' && chars.get(index + 1) == Some(&b':') {
            if close.is_none_or(|close| close < index + 2) {
                close = chars
                    .get(index + 2..)
                    .and_then(|rest| rest.iter().position(|c| *c == b']'))
                    .map(|at| at + index + 2);
            }
            let end = close?;
            if end > index + 2 && chars[end - 1] == b':' {
                let named = named_class(&chars[index + 2..end - 1])?;
                ranges.extend(
                    named
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&[from, to]| (from, to)),
                );
                index = end + 1;
                continue;
            }
        }
        if byte == b'\\' && index + 1 < chars.len() {
            index += 1;
            byte = chars[index];
        }
        if chars.get(index + 1) == Some(&b'-')
            && index + 2 < chars.len()
            && chars[index + 2] != b']'
        {
            let mut last = chars[index + 2];
            index += 2;
            if last == b'\\' && index + 1 < chars.len() {
                index += 1;
                last = chars[index];
            }
            ranges.push((byte, last));
        } else {
            ranges.push((byte, byte));
        }
        index += 1;
    }
    None
}

/// Whether the last character has an odd number of backslashes before it.
fn last_is_escaped(line: &str) -> bool {
    let body = &line.as_bytes()[..line.len().saturating_sub(1)];
    body.iter().rev().take_while(|c| **c == b'\\').count() % 2 == 1
}

fn parse_line(raw: &str) -> Option<Pattern> {
    let mut line = raw.strip_suffix('\r').unwrap_or(raw);
    // Trailing spaces go unless escaped.
    while line.ends_with(' ') && !last_is_escaped(line) {
        line = &line[..line.len() - 1];
    }
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let negated = line.starts_with('!');
    if negated || line.starts_with("\\!") || line.starts_with("\\#") {
        line = &line[1..];
    }
    let folder_only = line.ends_with('/') && !last_is_escaped(line);
    if folder_only {
        line = &line[..line.len() - 1];
    }
    if line.is_empty() {
        return None;
    }
    let anchored = line.as_bytes()[..line.len() - 1].contains(&b'/');
    line = line.strip_prefix('/').unwrap_or(line);

    let chars = line.as_bytes();
    let mut tokens = if anchored {
        Vec::new()
    } else {
        vec![Token::Folders]
    };
    let mut index = 0;
    while index < chars.len() {
        let byte = chars[index];
        if byte == b'*'
            && chars.get(index + 1) == Some(&b'*')
            && (index == 0 || chars[index - 1] == b'/')
        {
            let mut end = index + 2;
            while chars.get(end) == Some(&b'*') {
                end += 1;
            }
            match chars.get(end) {
                Some(b'/') => {
                    tokens.push(Token::Folders);
                    index = end + 1;
                    continue;
                }
                None => {
                    tokens.push(Token::Any);
                    index = end;
                    continue;
                }
                _ => {}
            }
        }
        match byte {
            b'*' => tokens.push(Token::Star),
            b'?' => tokens.push(Token::One),
            b'[' => {
                let (token, end) = parse_class(chars, index)?;
                tokens.push(token);
                index = end;
            }
            b'\\' if index + 1 < chars.len() => {
                index += 1;
                tokens.push(Token::Byte(chars[index]));
            }
            _ => tokens.push(Token::Byte(byte)),
        }
        index += 1;
    }
    // Without a slash, no token after the leading `folders` can consume one, so
    // the rule can only match the last segment.
    let basename_only =
        !anchored && !line.contains('/') && !tokens.iter().any(|t| matches!(t, Token::Any));
    if basename_only {
        tokens.remove(0);
    }
    Some(Pattern {
        basename_only,
        tokens,
        negated,
        folder_only,
    })
}

/// States are token positions; a `folders` token partway through a segment
/// uses `position + count + 1` and may only finish after the next `/`.
struct States {
    list: Vec<usize>,
    held: Vec<bool>,
}

impl States {
    fn new(size: usize) -> Self {
        Self {
            list: Vec::with_capacity(size),
            held: vec![false; size],
        }
    }

    fn insert(&mut self, state: usize) -> bool {
        if self.held[state] {
            return false;
        }
        self.held[state] = true;
        self.list.push(state);
        true
    }

    /// Wildcards also match nothing, so reaching one reaches the token after.
    fn reach(&mut self, tokens: &[Token], mut position: usize) {
        while position <= tokens.len() && self.insert(position) {
            if !matches!(
                tokens.get(position),
                Some(Token::Star | Token::Any | Token::Folders)
            ) {
                return;
            }
            position += 1;
        }
    }

    fn clear(&mut self) {
        for state in self.list.drain(..) {
            self.held[state] = false;
        }
    }
}

fn matches(tokens: &[Token], path: &[u8]) -> bool {
    let offset = tokens.len() + 1;
    let mut current = States::new(offset * 2);
    let mut next = States::new(offset * 2);
    current.reach(tokens, 0);
    for &byte in path {
        next.clear();
        for &state in &current.list {
            let position = if state >= offset {
                state - offset
            } else {
                state
            };
            let Some(token) = tokens.get(position) else {
                continue;
            };
            match token {
                Token::Byte(expected) if *expected == byte => next.reach(tokens, position + 1),
                Token::One if byte != b'/' => next.reach(tokens, position + 1),
                Token::Class { negated, ranges } => {
                    let inside = ranges
                        .iter()
                        .any(|(first, last)| *first <= byte && byte <= *last);
                    if byte != b'/' && inside != *negated {
                        next.reach(tokens, position + 1);
                    }
                }
                Token::Star if byte != b'/' => next.reach(tokens, position),
                Token::Any => next.reach(tokens, position),
                Token::Folders if byte == b'/' => next.reach(tokens, position),
                Token::Folders => {
                    next.insert(position + offset);
                }
                _ => {}
            }
        }
        if next.list.is_empty() {
            return false;
        }
        std::mem::swap(&mut current, &mut next);
    }
    current.held[tokens.len()]
}

impl IgnoreFile {
    pub(crate) fn parse(contents: &str) -> Self {
        Self(contents.split('\n').filter_map(parse_line).collect())
    }

    /// The last pattern that matches decides.
    pub(crate) fn decide(&self, relative: &str, is_folder: bool) -> Option<Decision> {
        let basename = relative.rsplit('/').next().unwrap_or(relative);
        self.0
            .iter()
            .rev()
            .filter(|pattern| is_folder || !pattern.folder_only)
            .find(|pattern| {
                let path = if pattern.basename_only {
                    basename
                } else {
                    relative
                };
                matches(&pattern.tokens, path.as_bytes())
            })
            .map(|pattern| {
                if pattern.negated {
                    Decision::Included
                } else {
                    Decision::Ignored
                }
            })
    }

    pub(crate) fn read(path: &Path) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        Some(Self::parse(&String::from_utf8_lossy(&bytes)))
    }
}

/// The nearest `.ignore` below `root` with a pattern matching a path decides.
pub(crate) struct Decider<'a> {
    root: &'a Path,
    files: HashMap<String, Option<IgnoreFile>>,
}

impl<'a> Decider<'a> {
    pub(crate) fn new(root: &'a Path) -> Self {
        Self {
            root,
            files: HashMap::new(),
        }
    }

    pub(crate) fn decide(&mut self, relative: &str, is_folder: bool) -> Option<Decision> {
        let mut end = relative.len();
        loop {
            end = relative[..end].rfind('/').unwrap_or(0);
            let folder = &relative[..end];
            let root = self.root;
            let file = self
                .files
                .entry(folder.to_string())
                .or_insert_with(|| IgnoreFile::read(&root.join(folder).join(".ignore")));
            let below = if end == 0 {
                relative
            } else {
                &relative[end + 1..]
            };
            if let Some(found) = file.as_ref().and_then(|file| file.decide(below, is_folder)) {
                return Some(found);
            }
            if end == 0 {
                return None;
            }
        }
    }
}
