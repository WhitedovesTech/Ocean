//! What a shell command an agent ran did to pull requests
//! (`PullRequestSyncReactor.ts`): which ones it opened, merged or closed, and
//! whether it pushed. Only GitHub's commands, the host this server reads.

use std::sync::LazyLock;

use serde_json::{Value, json};

use crate::scheduled::json::{js_space, js_trim};

/// Where a shell starts a command, past assignments and wrappers.
const COMMAND_START: &str = r"(?:^|[;&|({`\n]|\b(?:do|then|else)[\s])[\s]*(?:(?:[A-Za-z0-9_]+=[^\s]*|env|time|nohup|timeout[\s]+[^\s]+)[\s]+)*";
const CREATE: &str = r"(?<![A-Za-z0-9_])gh[\s]+pr[\s]+(?:create|new)(?![A-Za-z0-9_])";
const CLOSE: &str =
    r"(?<![A-Za-z0-9_])gh[\s]+(?:pr[\s]+(?:merge|close)|stack[\s]+merge)(?![A-Za-z0-9_])";

fn compiled(source: &str) -> fancy_regex::Regex {
    let space = r"\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";
    // JavaScript's white space, in and out of brackets.
    let source = source
        .replace(r"[^\s", &format!("[^{space}"))
        .replace(r"\s", &format!("[{space}]"))
        .replace(&format!("[[{space}]"), &format!("[{space}"));
    fancy_regex::Regex::new(&source).unwrap_or_else(|error| unreachable!("{error}"))
}

static CREATE_RUN: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| compiled(&format!(r"{COMMAND_START}{CREATE}(?=$|[\s;&|)])")));
static CREATE_ANYWHERE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| compiled(CREATE));
static PUSH: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    compiled(&format!(
        r"{COMMAND_START}(?:git(?:[\s]+-[cC][\s]+[^\s]+)*[\s]+push|gh[\s]+stack[\s]+(?:push|submit)|cafe[\s]+stack[\s]+submit|jj[\s]+git[\s]+push)(?=$|[\s;&|)])"
    ))
});
static CLOSES: LazyLock<fancy_regex::Regex> = LazyLock::new(|| compiled(CLOSE));
static LISTS: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    compiled(
        r"(?<![A-Za-z0-9_])(?:gh[\s]+(?:pr[\s]+(?:list|status)|search[\s]+prs|api)|glab[\s]+(?:mr[\s]+list|api))(?![A-Za-z0-9_])",
    )
});

fn found(pattern: &fancy_regex::Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

fn count(pattern: &fancy_regex::Regex, text: &str) -> usize {
    pattern.find_iter(text).take_while(Result::is_ok).count()
}

fn space_at(bytes: &str, at: usize) -> bool {
    bytes[at..].chars().next().is_some_and(js_space)
}

/// One shell word, as the piece pattern of the wrappers reads it.
fn words(wrapped: &str) -> String {
    let chars: Vec<char> = wrapped.chars().collect();
    let mut out = String::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        match c {
            '"' => {
                // A double-quoted piece, its escapes of `" \ $ `` ` `` undone.
                let mut end = at + 1;
                while end < chars.len() && chars[end] != '"' {
                    end += if chars[end] == '\\' { 2 } else { 1 };
                }
                if end >= chars.len() {
                    out.push('"');
                    at += 1;
                    continue;
                }
                let mut next = at + 1;
                while next < end {
                    if chars[next] == '\\'
                        && matches!(chars.get(next + 1), Some('"' | '\\' | '$' | '`'))
                    {
                        next += 1;
                    }
                    out.push(chars[next]);
                    next += 1;
                }
                at = end + 1;
            }
            '\'' => match chars[at + 1..].iter().position(|c| *c == '\'') {
                Some(length) => {
                    out.extend(&chars[at + 1..at + 1 + length]);
                    at += length + 2;
                }
                None => {
                    out.push('\'');
                    at += 1;
                }
            },
            '\\' if at + 1 < chars.len() => {
                out.push(chars[at + 1]);
                at += 2;
            }
            c if js_space(c) => at += 1,
            c => {
                out.push(c);
                at += 1;
            }
        }
    }
    out
}

/// The script a shell input runs, out of Codex's shell invocation.
fn shell_script(input: &str) -> String {
    static POSIX: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        compiled(r#"^[\s]*(?:[^\s]*/)?(?:ba|z|da|k)?sh[\s]+-l?c[\s]+(?=["'])((?s:.)*)$"#)
    });
    static POWERSHELL: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        compiled(
            r#"(?i)^[\s]*(?:"(?:[^"]*[\\/])?(?:pwsh|powershell)(?:\.exe)?"|(?:[^\s]*[\\/])?(?:pwsh|powershell)(?:\.exe)?)[\s]+(?:-NoProfile[\s]+)?-c(?:ommand)?[\s]+((?:"(?:\\.|[^"\\])*"(?!")|'[^']*'(?!'(?!\^)))+)[\s]*$"#,
        )
    });
    static OPAQUE: LazyLock<fancy_regex::Regex> =
        LazyLock::new(|| compiled(r#"[`‘’‚‛“”„]|<#|@["'][^\n\S]*\n|(?:^|[\s])--%"#));
    let captured = |pattern: &fancy_regex::Regex| {
        pattern
            .captures(input)
            .ok()
            .flatten()
            .and_then(|found| found.get(1).map(|group| group.as_str().to_string()))
    };
    let posix = captured(&POSIX);
    let is_posix = posix.is_some();
    let Some(wrapped) = posix.or_else(|| captured(&POWERSHELL)) else {
        return input.to_string();
    };
    let script = words(&wrapped);
    if is_posix {
        return script;
    }
    // PowerShell backslashes are literal; its own quoting stays unread.
    if found(&OPAQUE, &script) {
        input.to_string()
    } else {
        script.replace('\\', "\\\\")
    }
}

/// A heredoc opener at `at`: where it ends and its tag.
fn heredoc_opener(script: &str, at: usize) -> Option<(usize, &str)> {
    let bytes = script.as_bytes();
    let mut next = at;
    if !script[next..].starts_with("<<") {
        return None;
    }
    next += 2;
    if bytes.get(next) == Some(&b'-') {
        next += 1;
    }
    while matches!(bytes.get(next), Some(b' ' | b'\t')) {
        next += 1;
    }
    let quote = bytes
        .get(next)
        .copied()
        .filter(|b| matches!(b, b'\'' | b'"'));
    if quote.is_some() {
        next += 1;
    }
    let start = next;
    while bytes
        .get(next)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        next += 1;
    }
    if next == start {
        return None;
    }
    let tag = &script[start..next];
    if let Some(quote) = quote {
        if bytes.get(next) != Some(&quote) {
            return None;
        }
        next += 1;
    }
    Some((next, tag))
}

/// Where a heredoc body after the newline at `line_start` ends.
fn heredoc_body_end(script: &str, mut line_start: usize, tag: &str) -> usize {
    loop {
        let after = line_start + 1;
        let line_end = script[after.min(script.len())..]
            .find('\n')
            .map(|at| at + after);
        let end = line_end.unwrap_or(script.len());
        if js_trim(&script[after.min(end)..end]) == tag {
            return end;
        }
        match line_end {
            Some(next) => line_start = next,
            None => return script.len(),
        }
    }
}

fn heredoc_end(script: &str, at: usize) -> Option<usize> {
    let (end, tag) = heredoc_opener(script, at)?;
    let line_start = script[end..].find('\n')? + end;
    Some(heredoc_body_end(script, line_start, tag))
}

/// Where a double-quoted string opened at `at` ends; a heredoc opened by `$(`
/// inside it is read first.
fn double_quote_end(script: &str, at: usize) -> usize {
    let bytes = script.as_bytes();
    let mut index = at + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => return index + 1,
            b'\\' => index += 2,
            _ if bytes[index..].starts_with(b"$(") => {
                let mut opener = index + 2;
                while opener < bytes.len() && !matches!(bytes[opener], b'"' | b'(' | b')') {
                    if bytes[opener..].starts_with(b"<<") {
                        break;
                    }
                    opener += 1;
                }
                let end = script
                    .is_char_boundary(opener)
                    .then(|| heredoc_end(script, opener))
                    .flatten();
                index = end.unwrap_or(index + 2);
            }
            _ => index += 1,
        }
    }
    bytes.len()
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Escape,
    Text,
    Heredoc,
}

struct Carried {
    start: usize,
    end: usize,
    kind: Kind,
    opener: Option<usize>,
}

/// The nearest character boundary at or after `at`.
fn boundary(script: &str, at: usize) -> usize {
    let mut at = at.min(script.len());
    while !script.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// The text a script carries rather than runs: escapes, quoted strings,
/// comments and heredoc bodies.
fn carried(script: &str) -> Vec<Carried> {
    let bytes = script.as_bytes();
    let mut pieces = Vec::new();
    let mut pending: Vec<(usize, String)> = Vec::new();
    let mut word_start = true;
    let mut index = 0;
    while index < bytes.len() {
        let c = bytes[index];
        let mut carry: Option<(usize, Kind)> = None;
        if c == b'\n' && !pending.is_empty() {
            for (opener, tag) in pending.drain(..) {
                if index >= bytes.len() {
                    break;
                }
                let end = heredoc_body_end(script, index, &tag);
                pieces.push(Carried {
                    start: index,
                    end,
                    kind: Kind::Heredoc,
                    opener: Some(opener),
                });
                index = end;
            }
            continue;
        } else if c == b'\\' {
            // The escaped character goes with its backslash, however wide.
            let next = script[index + 1..].chars().next().map_or(1, char::len_utf8);
            carry = Some((index + 1 + next, Kind::Escape));
        } else if bytes[index..].starts_with(b"$'") {
            let mut end = index + 2;
            while end < bytes.len() && bytes[end] != b'\'' {
                end += if bytes[end] == b'\\' { 2 } else { 1 };
            }
            carry = Some((end + 1, Kind::Text));
        } else if c == b'\'' {
            let close = script[index + 1..].find('\'').map(|at| at + index + 1);
            carry = Some((close.map_or(bytes.len(), |at| at + 1), Kind::Text));
        } else if c == b'"' {
            carry = Some((double_quote_end(script, index), Kind::Text));
        } else if c == b'#' && word_start {
            let line_end = script[index..].find('\n').map(|at| at + index);
            carry = Some((line_end.unwrap_or(bytes.len()), Kind::Text));
        } else if bytes[index..].starts_with(b"<<<") {
            // A here-string, not a heredoc.
            index += 3;
            word_start = false;
            continue;
        } else if c == b'<'
            && let Some((end, tag)) = heredoc_opener(script, index)
        {
            pending.push((index, tag.to_string()));
            index = end;
            word_start = false;
            continue;
        }
        match carry {
            Some((end, kind)) => {
                let end = boundary(script, end);
                pieces.push(Carried {
                    start: index,
                    end,
                    kind,
                    opener: None,
                });
                index = end;
                word_start = false;
            }
            None => {
                let c = script[index..].chars().next().unwrap_or(' ');
                word_start = js_space(c) || matches!(c, ';' | '&' | '|' | '(');
                index += c.len_utf8();
            }
        }
    }
    pieces
}

fn replaced(script: &str, pieces: &[Carried], with: impl Fn(&Carried) -> String) -> String {
    let mut out = String::new();
    let mut index = 0;
    for piece in pieces {
        out.push_str(&script[index..piece.start.max(index)]);
        out.push_str(&with(piece));
        index = piece.end.max(index);
    }
    out.push_str(&script[index..]);
    out
}

/// The commands a script runs, without the text it carries.
fn shell_code(script: &str) -> String {
    replaced(script, &carried(script), |piece| match piece.kind {
        Kind::Escape => script[piece.start..piece.end].to_string(),
        Kind::Heredoc => String::new(),
        Kind::Text => "''".to_string(),
    })
}

/// A script split at the separators in its code, each heredoc body with the
/// segment that opened it.
fn segments(script: &str) -> Vec<String> {
    let pieces = carried(script);
    let masked = replaced(script, &pieces, |piece| "_".repeat(piece.end - piece.start));
    let heredocs: Vec<&Carried> = pieces
        .iter()
        .filter(|piece| piece.kind == Kind::Heredoc)
        .collect();
    let (mut body, mut owner) = (0, 0);
    let mut slice = |from: usize, to: usize| {
        let mut text = String::new();
        let mut position = from;
        while let Some(heredoc) = heredocs.get(body).filter(|h| h.start < to) {
            text.push_str(&script[position..heredoc.start.max(position)]);
            position = heredoc.end.max(position);
            body += 1;
        }
        text.push_str(&script[position..to.max(position)]);
        while let Some(heredoc) = heredocs
            .get(owner)
            .filter(|h| h.opener.is_some_and(|opener| opener < to))
        {
            text.push_str(&script[heredoc.start..heredoc.end]);
            owner += 1;
        }
        text
    };
    let mut parts = Vec::new();
    let mut start = 0;
    for (at, length) in separators(&masked) {
        parts.push(slice(start, at));
        start = at + length;
    }
    parts.push(slice(start, script.len()));
    parts
}

/// `&&`, `||`, `;`, `|` and newlines.
fn separators(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let length = if bytes[at..].starts_with(b"&&") || bytes[at..].starts_with(b"||") {
            2
        } else if matches!(bytes[at], b';' | b'|' | b'\n') {
            1
        } else {
            at += 1;
            continue;
        };
        found.push((at, length));
        at += length;
    }
    found
}

fn split_commands(code: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (at, length) in separators(code) {
        parts.push(&code[start..at]);
        start = at + length;
    }
    parts.push(&code[start..]);
    parts
}

pub fn pushes(input: &str) -> bool {
    found(&PUSH, &shell_code(&shell_script(input)))
}

pub fn closes_or_merges(input: &str) -> bool {
    found(&CLOSES, input)
}

/// `host/owner/repo`, number and repository of a GitHub pull request address.
pub(crate) fn pull_request_url(value: &str) -> Option<(String, String, u64)> {
    let url = url::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    // Without a port, as Node's parsed links name hosts.
    let host = url.host_str()?.to_string();
    let mut parts = url.path().strip_prefix('/')?.split('/');
    let owner = parts.next().filter(|part| !part.is_empty())?;
    let name = parts.next().filter(|part| !part.is_empty())?;
    (parts.next()? == "pull").then_some(())?;
    let number = parts.next()?;
    number.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
    let number = number.parse().ok()?;
    Some((host, format!("{owner}/{name}"), number))
}

fn url_lines() -> &'static fancy_regex::Regex {
    static LINE: LazyLock<fancy_regex::Regex> =
        LazyLock::new(|| compiled(r"(?m)^[ \t]*(https?://[^\s]+)[ \t]*\r?$"));
    &LINE
}

/// The pull requests a command opened: addresses on lines of their own in the
/// output of a command that runs `gh pr create`, none it names itself.
pub fn created_by(input: &str, output: &str) -> Vec<Value> {
    if !found(&CREATE_ANYWHERE, input) {
        return Vec::new();
    }
    let script = shell_script(input);
    let code = shell_code(&script);
    let creates = count(&CREATE_RUN, &code);
    if creates == 0 {
        return Vec::new();
    }
    let others: Vec<&str> = split_commands(&code)
        .into_iter()
        .filter(|part| count(&CREATE_RUN, part) == 0)
        .collect();
    if found(&LISTS, &others.join("\n")) {
        return Vec::new();
    }
    let other_script = segments(&script)
        .into_iter()
        .filter(|segment| count(&CREATE_RUN, &shell_code(segment)) == 0)
        .collect::<Vec<_>>()
        .join("\n");
    let mut created: Vec<(String, Value)> = Vec::new();
    for line in url_lines().captures_iter(output).map_while(Result::ok) {
        let Some(url) = line.get(1).map(|group| group.as_str()) else {
            continue;
        };
        let Some((host, repository, number)) = pull_request_url(url) else {
            continue;
        };
        if names_number(&other_script, number) {
            continue;
        }
        let (host, repository) = super::normalized(&host, &repository);
        let key = format!("{host}/{repository}#{number}");
        let link = json!({ "host": host, "repository": repository, "number": number, "url": url });
        match created.iter_mut().find(|(found, _)| *found == key) {
            Some((_, held)) => *held = link,
            None => created.push((key, link)),
        }
    }
    if created.len() > creates {
        return Vec::new();
    }
    created.into_iter().map(|(_, link)| link).collect()
}

/// Whether text names `number` as a word, as `gh pr view 12` does.
fn names_number(text: &str, number: u64) -> bool {
    let wanted = number.to_string();
    text.match_indices(&wanted).any(|(at, _)| {
        let before = at == 0
            || text[..at]
                .chars()
                .next_back()
                .is_some_and(|c| js_space(c) || "#/=(\"'".contains(c));
        let after = at + wanted.len();
        let after = after == text.len()
            || space_at(text, after)
            || text[after..].starts_with([')', ';', '&', '|', '/', '"', '\'']);
        before && after
    })
}

/// The pull requests a merge or close command names; `None` is "any", as a
/// bare `gh pr merge` on the checked-out branch names none.
pub fn closed_by(input: &str) -> Option<Vec<u64>> {
    static WRAPPER: LazyLock<fancy_regex::Regex> =
        LazyLock::new(|| compiled(r#"^[^\s]+ -l?c ((?:"(?:\\(?s:.)|[^"\\])*"|'[^']*')+)$"#));
    let wrapped = WRAPPER
        .captures(input)
        .ok()
        .flatten()
        .and_then(|found| found.get(1).map(|group| group.as_str().to_string()));
    let command = match wrapped {
        Some(script) => shell_words(&script)
            .into_iter()
            .map(|word| match word.quote {
                Some('"') => unescaped(&word.text, "\\\"$`"),
                _ => word.text,
            })
            .collect(),
        None => input.to_string(),
    };
    let mut named: Vec<u64> = Vec::new();
    for found in CLOSES.find_iter(&command).map_while(Result::ok) {
        let rest = &command[found.start()..];
        let arguments = rest.split([';', '&', '|', '\n']).next().unwrap_or_default();
        let mut target = None;
        let mut end = None;
        for word in shell_words(arguments) {
            // The tail of a word such as `"Fix for "19` is not a whole word.
            let continues = end == Some(word.start);
            end = Some(word.end);
            if continues {
                continue;
            }
            // A comment ends the command.
            if word.quote.is_none() && comment(&word.text) {
                break;
            }
            let value = match word.quote {
                Some(_) => word.text,
                None => bare(&word.text),
            };
            target = named_number(&value);
            if target.is_some() {
                break;
            }
        }
        let number = target?;
        if !named.contains(&number) {
            named.push(number);
        }
    }
    (!named.is_empty()).then_some(named)
}

fn comment(word: &str) -> bool {
    word.strip_prefix('#')
        .is_some_and(|rest| rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Escapes and quotes taken off a bare word.
fn bare(word: &str) -> String {
    let mut out = String::new();
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            '"' | '\'' => {}
            c => out.push(c),
        }
    }
    out
}

fn unescaped(text: &str, escapable: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some(next)) if escapable.contains(*next) => {}
            _ => out.push(c),
        }
    }
    out
}

/// `12`, `#12`, `--id=12` or a pull request's address.
fn named_number(word: &str) -> Option<u64> {
    let number = word.strip_prefix("--id=").unwrap_or(word);
    let number = number.strip_prefix('#').unwrap_or(number);
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if digits(number) {
        return number.parse().ok();
    }
    if word.starts_with('-') || word.chars().any(js_space) {
        return None;
    }
    let path = word.strip_suffix('/').unwrap_or(word);
    let (rest, last) = path.rsplit_once('/')?;
    let kind = rest.rsplit_once('/').map(|(_, kind)| kind)?;
    (matches!(kind, "pull" | "pulls" | "merge_requests") && digits(last))
        .then(|| last.parse().ok())?
}

struct Word {
    start: usize,
    end: usize,
    quote: Option<char>,
    /// Inside the quotes for a quoted word, as written for a bare one.
    text: String,
}

/// Quoted and bare shell words. An unclosed quote runs to the end; a closed
/// one right after `=` stays in the word before it.
fn shell_words(text: &str) -> Vec<Word> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let at = |index: usize| chars.get(index).map_or(text.len(), |(at, _)| *at);
    // Where a quote opened at `index` closes, when it does.
    let closing = |index: usize, quote: char| {
        let mut next = index + 1;
        while next < chars.len() {
            if chars[next].1 == quote {
                return Some(next);
            }
            next += if quote == '"' && chars[next].1 == '\\' {
                2
            } else {
                1
            };
        }
        None
    };
    let mut words = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index].1;
        if js_space(c) {
            index += 1;
        } else if c == '"' || c == '\'' {
            let close = closing(index, c).unwrap_or(chars.len());
            let end = (close + 1).min(chars.len());
            words.push(Word {
                start: at(index),
                end: at(end),
                quote: Some(c),
                text: text[at(index + 1)..at(close)].to_string(),
            });
            index = end;
        } else {
            let start = index;
            while index < chars.len() {
                match chars[index].1 {
                    '\\' => index += 2,
                    c if js_space(c) || c == '"' || c == '\'' => break,
                    _ => index += 1,
                }
            }
            index = index.min(chars.len());
            if index > start && chars[index - 1].1 == '=' {
                let quoted = chars
                    .get(index)
                    .filter(|(_, c)| matches!(c, '"' | '\''))
                    .and_then(|(_, c)| closing(index, *c));
                if let Some(close) = quoted {
                    index = close + 1;
                }
            }
            if index == start {
                // A lone backslash at the end.
                index += 1;
                continue;
            }
            words.push(Word {
                start: at(start),
                end: at(index),
                quote: None,
                text: text[at(start)..at(index)].to_string(),
            });
        }
    }
    words
}

/// The pull requests an Ocean `pull_request_merge` call merges, or nothing for
/// another tool or an automatic merge, which the host makes later. A stack
/// merge also merges the layers below, so it names "any".
pub fn merged_by_tool(tool_name: &str, input: &Value) -> Option<Option<Vec<u64>>> {
    static MERGE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        compiled(
            r"(?i)^(?:(?:mcp[-_]{1,2})?ocean(?:[-_]direct)?(?:__|[-_.:/ ]|[\s]*·[\s]*))?pull_request_merge$",
        )
    });
    if !found(&MERGE, tool_name) {
        return None;
    }
    // Some providers nest the arguments under `args`.
    let fields = match &input["args"] {
        nested @ Value::Object(_) => nested,
        _ => input,
    };
    if fields["auto"] == true {
        return None;
    }
    Some(
        fields["number"]
            .as_u64()
            .filter(|_| fields["stack"] != true)
            .map(|number| vec![number]),
    )
}

/// Whether an ended command failed: a reported exit code outranks its output.
pub fn command_failed(item: &Value) -> bool {
    if let Some(code) = item["exitCode"].as_i64() {
        return code != 0;
    }
    if item["outputIndicatesFailure"] == true {
        return true;
    }
    static HINT: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        compiled(
            r"(?im)exit(?:ed)? with exit code[\s]+[1-9][0-9]*|^[ \t]*(?:(?:command|process)[ \t]+)?exit(?:ed)? with code[ \t]+[1-9][0-9]*\.?[ \t]*\r?$|exit code[\s]*[:\s][\s]*[1-9][0-9]*(?![A-Za-z0-9_])",
        )
    });
    found(&HINT, item["output"].as_str().unwrap_or_default())
}
