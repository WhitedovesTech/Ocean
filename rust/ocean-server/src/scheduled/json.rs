//! JSON as `JSON.parse` and `JSON.stringify` read and write it, for text a
//! webhook sender chose: keys keep their order, and an integer too large for a
//! double keeps its digits.

/// Deeper nesting than this is read as not being JSON.
const DEPTH: usize = 512;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// The number as written.
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// A pattern written in this crate.
pub(crate) fn pattern(source: &str) -> regex::Regex {
    regex::Regex::new(source).unwrap_or_else(|error| unreachable!("{error}"))
}

/// Whether JavaScript counts `c` as white space.
pub fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(js_space)
}

/// `String(value)` of a number.
pub fn js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value == 0.0 {
        return "0".into();
    }
    if value < 0.0 {
        return format!("-{}", js_number(-value));
    }
    if value.is_infinite() {
        return "Infinity".into();
    }
    // The shortest digits that read back, and the power of ten of the first.
    let written = format!("{value:e}");
    let (mantissa, exponent) = written.split_once('e').unwrap_or((&written, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let point = exponent.parse::<i64>().unwrap_or(0) + 1;
    let count = digits.len() as i64;
    if count <= point && point <= 21 {
        return format!("{digits}{}", "0".repeat((point - count) as usize));
    }
    if 0 < point && point <= 21 {
        let (whole, rest) = digits.split_at(point as usize);
        return format!("{whole}.{rest}");
    }
    if -6 < point && point <= 0 {
        return format!("0.{}{digits}", "0".repeat((-point) as usize));
    }
    let sign = if point > 0 { "+" } else { "-" };
    let (first, rest) = digits.split_at(1);
    let dot = if rest.is_empty() { "" } else { "." };
    format!("{first}{dot}{rest}e{sign}{}", (point - 1).abs())
}

/// The text a number prints as: its own digits when it is an integer a double
/// cannot hold exactly.
pub fn number_text(written: &str) -> String {
    let value: f64 = written.parse().unwrap_or(f64::NAN);
    let digits = written.strip_prefix('-').unwrap_or(written);
    let integer = digits.bytes().all(|b| b.is_ascii_digit());
    if integer && value.abs() > 9_007_199_254_740_991.0 {
        return written.to_string();
    }
    js_number(value)
}

pub fn parse(text: &str) -> Option<Json> {
    let mut reader = Reader {
        text,
        at: 0,
        depth: 0,
    };
    let value = reader.value()?;
    reader.space();
    (reader.at == text.len()).then_some(value)
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn word(&mut self, word: &str, value: Json) -> Option<Json> {
        self.text[self.at..].starts_with(word).then(|| {
            self.at += word.len();
            value
        })
    }

    fn value(&mut self) -> Option<Json> {
        self.space();
        match self.peek()? {
            b'n' => self.word("null", Json::Null),
            b't' => self.word("true", Json::Bool(true)),
            b'f' => self.word("false", Json::Bool(false)),
            b'"' => self.string().map(Json::String),
            b'[' => self.array(),
            b'{' => self.object(),
            _ => self.number(),
        }
    }

    fn array(&mut self) -> Option<Json> {
        self.depth += 1;
        if self.depth > DEPTH {
            return None;
        }
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if !self.eat(b']') {
            loop {
                items.push(self.value()?);
                self.space();
                if self.eat(b']') {
                    break;
                }
                if !self.eat(b',') {
                    return None;
                }
            }
        }
        self.depth -= 1;
        Some(Json::Array(items))
    }

    fn object(&mut self) -> Option<Json> {
        self.depth += 1;
        if self.depth > DEPTH {
            return None;
        }
        self.at += 1;
        let mut fields: Vec<(String, Json)> = Vec::new();
        // A repeated key keeps its first place and takes its last value.
        let mut seen = std::collections::HashMap::new();
        self.space();
        if !self.eat(b'}') {
            loop {
                self.space();
                if self.peek() != Some(b'"') {
                    return None;
                }
                let key = self.string()?;
                self.space();
                if !self.eat(b':') {
                    return None;
                }
                let value = self.value()?;
                match seen.get(&key) {
                    Some(&place) => {
                        let place: usize = place;
                        fields[place].1 = value;
                    }
                    None => {
                        seen.insert(key.clone(), fields.len());
                        fields.push((key, value));
                    }
                }
                self.space();
                if self.eat(b'}') {
                    break;
                }
                if !self.eat(b',') {
                    return None;
                }
            }
        }
        self.depth -= 1;
        Some(Json::Object(fields))
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.at;
        self.eat(b'-');
        let digits = |reader: &mut Self| {
            let from = reader.at;
            while reader.peek().is_some_and(|b| b.is_ascii_digit()) {
                reader.at += 1;
            }
            reader.at > from
        };
        if !self.eat(b'0') && !digits(self) {
            return None;
        }
        if self.eat(b'.') && !digits(self) {
            return None;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _ = self.eat(b'+') || self.eat(b'-');
            if !digits(self) {
                return None;
            }
        }
        Some(Json::Number(self.text[start..self.at].to_string()))
    }

    fn hex4(&mut self) -> Option<u32> {
        let written = self.text.get(self.at..self.at + 4)?;
        if !written.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        self.at += 4;
        u32::from_str_radix(written, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let start = self.at;
            while self
                .peek()
                .is_some_and(|b| b != b'"' && b != b'\\' && b >= 0x20)
            {
                self.at += 1;
            }
            out.push_str(&self.text[start..self.at]);
            match self.peek()? {
                b'"' => {
                    self.at += 1;
                    return Some(out);
                }
                b'\\' => self.at += 1,
                _ => return None,
            }
            let escape = self.peek()?;
            self.at += 1;
            out.push(match escape {
                b'"' => '"',
                b'\\' => '\\',
                b'/' => '/',
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let mut unit = self.hex4()?;
                    if (0xD800..0xDC00).contains(&unit) && self.text[self.at..].starts_with("\\u") {
                        let back = self.at;
                        self.at += 2;
                        let low = self.hex4()?;
                        if (0xDC00..0xE000).contains(&low) {
                            unit = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                        } else {
                            self.at = back;
                        }
                    }
                    // Half a pair is written out as the replacement character.
                    char::from_u32(unit).unwrap_or('\u{fffd}')
                }
                _ => return None,
            });
        }
    }
}

/// An object's fields in the order JavaScript walks them: array indexes by
/// number, then the rest as they came.
pub fn ordered(fields: &[(String, Json)]) -> Vec<&(String, Json)> {
    let index = |key: &str| {
        key.parse::<u32>()
            .ok()
            .filter(|n| *n != u32::MAX && n.to_string() == key)
    };
    let mut indexed: Vec<_> = fields.iter().filter(|(k, _)| index(k).is_some()).collect();
    indexed.sort_by_key(|(key, _)| index(key));
    indexed.extend(fields.iter().filter(|(k, _)| index(k).is_none()));
    indexed
}

/// `JSON.stringify(value, null, 2)`.
pub fn pretty(value: &Json) -> String {
    let mut out = String::new();
    write(value, 0, &mut out);
    out
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

fn write(value: &Json, indent: usize, out: &mut String) {
    let open = |out: &mut String, indent: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(indent));
    };
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
        Json::Number(written) => {
            let text = number_text(written);
            out.push_str(if text.ends_with("Infinity") {
                "null"
            } else {
                &text
            });
        }
        Json::String(value) => out.push_str(&quoted(value)),
        Json::Array(items) if items.is_empty() => out.push_str("[]"),
        Json::Array(items) => {
            out.push('[');
            for (place, item) in items.iter().enumerate() {
                if place > 0 {
                    out.push(',');
                }
                open(out, indent + 1);
                write(item, indent + 1, out);
            }
            open(out, indent);
            out.push(']');
        }
        Json::Object(fields) if fields.is_empty() => out.push_str("{}"),
        Json::Object(fields) => {
            out.push('{');
            for (place, (key, item)) in ordered(fields).into_iter().enumerate() {
                if place > 0 {
                    out.push(',');
                }
                open(out, indent + 1);
                out.push_str(&quoted(key));
                out.push_str(": ");
                write(item, indent + 1, out);
            }
            open(out, indent);
            out.push('}');
        }
    }
}
