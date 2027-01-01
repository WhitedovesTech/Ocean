//! What happens to a transcript after recognition: custom words, aliases and
//! filler removal. A port of `customWords.ts`, `fillerWords.ts`,
//! `nativeLanguage.ts` and the language rule in `packages/shared/src/speech.ts`.

use std::collections::{HashMap, HashSet};

use fancy_regex::Regex as Lookaround;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use super::options::{Word, length};

/// Languages every cloud provider takes as a hint.
pub const CLOUD_LANGUAGES: &str = "ar bg ca cs da de el en es fa fi fr hi hr hu id it ja ko mk ms nl pl pt ro ru sk sv th tr uk ur vi zh";

/// The language a model can produce for the requested one.
pub fn effective_language(languages: &[&str], detects: bool, intent: &str) -> String {
    if languages.len() == 1 {
        return languages[0].to_string();
    }
    if intent != "auto" && languages.contains(&intent) {
        return intent.to_string();
    }
    if detects {
        return "auto".to_string();
    }
    languages
        .iter()
        .find(|language| **language == "en")
        .or(languages.first())
        .map_or("auto", |language| language)
        .to_string()
}

pub fn cloud_language(intent: &str) -> String {
    let languages: Vec<&str> = CLOUD_LANGUAGES.split(' ').collect();
    effective_language(&languages, true, intent)
}

/// The loaded model's own spelling of the language; "auto" gives no hint.
pub fn native_language(advertised: &[String], language: &str) -> Option<String> {
    if language == "auto" {
        return None;
    }
    let tag = |value: &str| value.to_lowercase().replace('_', "-");
    let wanted = tag(language);
    advertised
        .iter()
        .find(|entry| *entry == language)
        .or_else(|| advertised.iter().find(|entry| tag(entry) == wanted))
        .or_else(|| {
            if wanted.contains('-') {
                None
            } else {
                advertised
                    .iter()
                    .find(|entry| tag(entry).split('-').next() == Some(wanted.as_str()))
            }
        })
        .cloned()
        .or_else(|| Some(language.to_string()))
}

/// Hints first, so they survive the 100-term cap.
pub fn recognition_words<'a>(
    hints: &'a [String],
    terms: impl IntoIterator<Item = &'a str>,
    accepts: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut seen = HashSet::new();
    hints
        .iter()
        .map(String::as_str)
        .chain(terms)
        .filter(|word| seen.insert(word.to_string()))
        .filter(|word| accepts(word))
        .take(100)
        .map(str::to_string)
        .collect()
}

pub fn normalize_words(words: &[Word]) -> Vec<Word> {
    let normalize = |word: &str| word.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut seen = HashSet::new();
    words
        .iter()
        .filter_map(|entry| {
            let term = normalize(&entry.term);
            let key = term.to_lowercase();
            if term.is_empty() || length(&term) > 50 || !seen.insert(key) {
                return None;
            }
            let mut aliases: Vec<String> = entry
                .aliases
                .iter()
                .filter_map(|alias| {
                    let value = normalize(alias);
                    let ok = !value.is_empty()
                        && length(&value) <= 50
                        && seen.insert(value.to_lowercase());
                    ok.then_some(value)
                })
                .collect();
            aliases.truncate(8);
            Some(Word { term, aliases })
        })
        .take(100)
        .collect()
}

const UNIVERSAL_FILLERS: [&str; 13] = [
    "uh", "uhm", "umm", "uhh", "uhhh", "ehh", "ehm", "ahm", "hmm", "hm", "mmm", "хм", "ммм",
];

fn language_fillers(language: &str) -> &'static [&'static str] {
    match language {
        "en" => &["um", "ah", "eh"],
        "de" => &["äh", "ähm"],
        "fr" => &["euh"],
        _ => &[],
    }
}

/// How often the cue is said as words of its own.
pub fn count_cue(text: &str, cue: &str) -> usize {
    if cue.is_empty() {
        return 0;
    }
    let words: Vec<String> = cue.split_whitespace().map(regex::escape).collect();
    let letter = r"[\p{L}\p{N}_]";
    Lookaround::new(&format!(
        "(?i)(?<!{letter}){}(?!{letter})",
        words.join(r"\s+")
    ))
    .map_or(0, |pattern| {
        pattern.find_iter(text).map_while(Result::ok).count()
    })
}

fn is_filler_comma(c: char) -> bool {
    matches!(c, ',' | '\u{ff0c}' | '\u{060c}' | '\u{3001}' | '\u{ff64}')
}

fn is_closing_punct(c: char) -> bool {
    matches!(
        c,
        ')' | ']' | '}' | '"' | '\'' | '\u{201d}' | '\u{2019}' | '\u{00ab}' | '\u{00bb}'
    )
}

fn is_sentence_terminal_or_ellipsis(c: char) -> bool {
    matches!(
        c,
        '.' | '!'
            | '?'
            | '\u{2026}'
            | '\u{3002}'
            | '\u{ff0e}'
            | '\u{ff61}'
            | '\u{0964}'
            | '\u{06d4}'
    )
}

fn is_word_or_symbol_end(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(
            c,
            '_' | '%' | '#' | '$' | '\u{20ac}' | '\u{00a3}' | '\u{00a5}'
        )
}

fn after_word_at(text: &str, at: usize) -> bool {
    let mut chars = text[..at].chars().rev().peekable();
    while let Some(&c) = chars.peek() {
        if is_closing_punct(c) {
            chars.next();
        } else {
            break;
        }
    }
    chars.next().is_some_and(is_word_or_symbol_end)
}

fn after_sentence_at(text: &str, at: usize) -> bool {
    let prefix = text[..at].trim_end_matches(|c: char| {
        (c.is_whitespace() && !matches!(c, '\r' | '\n')) || is_closing_punct(c)
    });
    match prefix.chars().next_back() {
        None | Some('\r' | '\n') => true,
        Some(c) => is_sentence_terminal_or_ellipsis(c),
    }
}

fn is_single_full_stop(ending: &str) -> bool {
    matches!(
        ending,
        "." | "\u{3002}" | "\u{ff0e}" | "\u{ff61}" | "\u{0964}" | "\u{06d4}"
    )
}

/// Removes hesitation words, keeping the correction cue for later cleanup.
pub fn remove_filler_words(text: &str, language: Option<&str>, cue: Option<&str>) -> String {
    const WORD: &str = r"[\p{L}\p{M}\p{N}_]";
    const COMMA: &str = ",，،、､";
    const SPACE: &str = r"[^\S\r\n]";
    let base = language
        .and_then(|language| language.split(['-', '_']).next())
        .map(str::to_lowercase);
    let cue_pat = cue
        .map(|cue| {
            cue.split_whitespace()
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join(r"\s+")
        })
        .filter(|cue| !cue.is_empty())
        .unwrap_or_else(|| "(?!)".to_string());
    let words = UNIVERSAL_FILLERS
        .iter()
        .chain(base.as_deref().map_or(&[][..], language_fillers))
        .map(|word| regex::escape(word))
        .collect::<Vec<_>>()
        .join("|");
    let cue_expr = format!("(?:{cue_pat})(?!{WORD})");
    // A dot inside a name such as hmm.ai is not a sentence end.
    let filler = format!(r"(?!{cue_expr})(?:{words})(?!\.?{WORD})");
    let not_cue = format!("(?!(?<!{WORD}){cue_expr})");
    let comma = format!("{not_cue}[{COMMA}]");
    // An ASCII mark glued to what follows starts the next token: !important, :root, !=, :).
    let next_token = format!(
        "(?![!?:;]+\\.*[^\\s{COMMA}\\p{{Terminal_Punctuation}}\\p{{Pe}}\\p{{Pf}}\"'“‘«…\\u{{2013}}\\u{{2014}}]|[:;]\\))"
    );
    // One full stop, or several marks such as "?!" and "...". French puts a space before "?".
    let ending = format!(
        r"(?:{SPACE}+(?!\.))?(?:{not_cue}{next_token}(?![{COMMA}])[\p{{Terminal_Punctuation}}…])+"
    );
    let pattern = format!(
        r"(?i)(?<!{WORD})({cue_expr})|(?<!{SPACE})((?:{SPACE}*{comma}){{0,3}}{SPACE}*)(?<!{WORD}){filler}(?:(?:{comma}|{SPACE})+{filler})*(?:{comma})?({ending}|\s*$)?"
    );
    let Ok(pattern) = Lookaround::new(&pattern) else {
        return text.trim().to_string();
    };
    let mut filtered = String::with_capacity(text.len());
    let mut cursor = 0;
    for found in pattern.captures_iter(text) {
        let Ok(caps) = found else {
            return text.trim().to_string();
        };
        let Some(whole) = caps.get(0) else {
            continue;
        };
        let at = whole.start();
        let end = whole.end();
        if at < cursor {
            continue;
        }
        filtered.push_str(&text[cursor..at]);
        if let Some(cue_match) = caps.get(1) {
            filtered.push_str(cue_match.as_str());
        } else {
            let separator = caps.get(2).map_or("", |m| m.as_str());
            let tail = caps.get(3).map_or("", |m| m.as_str());
            if tail.is_empty() && end < text.len() {
                filtered.push_str(separator);
            } else {
                let after_word = after_word_at(text, at);
                let after_comma = separator.chars().any(is_filler_comma)
                    || separator.chars().any(|c| !c.is_whitespace());
                let owns_ending = if !after_comma && after_sentence_at(text, at) {
                    !tail.contains('\u{2026}') && !tail.contains("..")
                } else {
                    is_single_full_stop(tail)
                };
                if !after_word && owns_ending {
                    // drop standalone filler and its own sentence terminator
                } else if after_word || after_comma {
                    filtered.push_str(tail);
                } else {
                    filtered.push_str(separator);
                    filtered.push_str(tail);
                }
            }
        }
        cursor = end;
    }
    filtered.push_str(&text[cursor..]);
    let spaced = match Regex::new(r"[^\S\r\n]{2,}") {
        Ok(spaces) => spaces.replace_all(&filtered, " ").into_owned(),
        Err(_) => filtered,
    };
    match Regex::new(r"[^\S\r\n]*([\r\n])[^\S\r\n]*") {
        Ok(breaks) => breaks.replace_all(&spaced, "$1").trim().to_string(),
        Err(_) => spaced.trim().to_string(),
    }
}

/// Words are read across at most this many tokens of the transcript.
const PHRASE_TOKENS: usize = 4;
const MATCH_THRESHOLD: f64 = 0.18;
// Scripts written without spaces, so a neighbor in one of them still ends a word.
const UNSPACED: &str = r"\p{scx=Han}\p{scx=Hiragana}\p{scx=Katakana}";

struct Key {
    word: String,
    key: Vec<u8>,
    inner_possessives: usize,
    has_possessive: bool,
    is_alpha: bool,
    soundex: String,
}

struct Match {
    word: String,
    score: f64,
    suffix: String,
}

fn ascii_simple(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn alpha_only(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphabetic())
}

fn match_key(value: &str) -> String {
    if ascii_simple(value) {
        return value.to_lowercase();
    }
    let normalized: String = value.nfc().collect();
    match Regex::new(r"[^\p{L}\p{M}\p{N}]+") {
        Ok(others) => others.replace_all(&normalized, "").to_lowercase(),
        Err(_) => normalized.to_lowercase(),
    }
}

fn soundex(value: &str) -> String {
    let code = |letter: u8| match letter {
        b'B' | b'F' | b'P' | b'V' => b'1',
        b'C' | b'G' | b'J' | b'K' | b'Q' | b'S' | b'X' | b'Z' => b'2',
        b'D' | b'T' => b'3',
        b'L' => b'4',
        b'M' | b'N' => b'5',
        b'R' => b'6',
        _ => b'0',
    };
    let upper = value.to_ascii_uppercase().into_bytes();
    let first = upper.first().copied().unwrap_or(0);
    let mut previous = code(first);
    let mut result = String::new();
    if first != 0 {
        result.push(first as char);
    }
    for letter in upper.iter().skip(1) {
        if result.len() >= 4 {
            break;
        }
        let next = code(*letter);
        if next != b'0' && next != previous {
            result.push(next as char);
        }
        previous = next;
    }
    result.push_str("000");
    result.chars().take(4).collect()
}

fn edit_distance(left: &[u8], right: &[u8]) -> usize {
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (i, a) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, b) in right.iter().enumerate() {
            let substitute = previous[j] + usize::from(a != b);
            current[j + 1] = substitute.min(current[j] + 1).min(previous[j + 1] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn is_apostrophe(c: char) -> bool {
    c == '\'' || c == '’'
}

fn possessive_suffix(value: &str) -> Option<&str> {
    let mut chars = value.char_indices().rev();
    let (_, s) = chars.next()?;
    let (at, apostrophe) = chars.next()?;
    (matches!(s, 's' | 'S') && is_apostrophe(apostrophe)).then(|| &value[at..])
}

fn inner_possessives(value: &str) -> usize {
    let chars: Vec<char> = value.chars().collect();
    chars
        .windows(3)
        .filter(|w| is_apostrophe(w[0]) && matches!(w[1], 's' | 'S') && w[2].is_whitespace())
        .count()
}

fn keys_of(words: &[String]) -> Vec<Key> {
    let mut keys = Vec::new();
    for word in words {
        let mut sources = vec![word.clone()];
        if word.contains('&') {
            sources.push(word.replace('&', " and "));
        }
        let inner = inner_possessives(word);
        let has_possessive = possessive_suffix(word).is_some();
        let mut seen = HashSet::new();
        for source in sources {
            let key = match_key(&source);
            // A term that loses its symbols to one letter (C# -> c) would claim every standalone letter.
            let lost = key
                != source
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>()
                    .to_lowercase();
            if (length(&key) < 2 && lost) || !seen.insert(key.clone()) || !ascii_simple(&key) {
                continue;
            }
            let is_alpha = alpha_only(&key);
            keys.push(Key {
                word: word.clone(),
                soundex: if is_alpha {
                    soundex(&key)
                } else {
                    String::new()
                },
                key: key.into_bytes(),
                inner_possessives: inner,
                has_possessive,
                is_alpha,
            });
        }
    }
    keys
}

fn best_match(phrase: &str, keys: &[Key]) -> Option<Match> {
    let key = match_key(phrase);
    let has_apostrophe = phrase.contains(is_apostrophe);
    let suffix = if has_apostrophe {
        possessive_suffix(phrase).unwrap_or("")
    } else {
        ""
    };
    let stem = if suffix.is_empty() {
        key.as_str()
    } else {
        let end = key.char_indices().next_back().map_or(0, |(at, _)| at);
        &key[..end]
    };
    if !ascii_simple(stem) || stem.len() > 50 {
        return None;
    }
    let inner = if has_apostrophe {
        inner_possessives(phrase)
    } else {
        0
    };
    let mut best: Option<Match> = None;
    for custom in keys {
        if inner > 0 && inner > custom.inner_possessives {
            continue;
        }
        let keep_suffix = !suffix.is_empty() && !custom.has_possessive;
        let candidate = if keep_suffix { stem } else { key.as_str() };
        let kept = || {
            if keep_suffix {
                suffix.to_string()
            } else {
                String::new()
            }
        };
        let (candidate_length, custom_length) = (length(candidate), custom.key.len());
        if candidate_length == custom_length && candidate.as_bytes() == custom.key {
            return Some(Match {
                word: custom.word.clone(),
                score: 0.0,
                suffix: kept(),
            });
        }
        if candidate_length < 4 || custom_length < 4 {
            continue;
        }
        let longest = candidate_length.max(custom_length) as f64;
        let difference = candidate_length.abs_diff(custom_length) as f64;
        if difference > (longest * 0.25).max(2.0) {
            continue;
        }
        let distance = edit_distance(candidate.as_bytes(), &custom.key) as f64 / longest;
        // Even with the phonetic discount, 0.6 and above never beats the threshold.
        if distance >= 0.6 {
            continue;
        }
        let mut score = distance;
        if custom.is_alpha
            && alpha_only(if keep_suffix { stem } else { &key })
            && soundex(candidate) == custom.soundex
        {
            score = distance * 0.3;
        }
        if score < MATCH_THRESHOLD && best.as_ref().is_none_or(|best| score < best.score) {
            best = Some(Match {
                word: custom.word.clone(),
                score,
                suffix: kept(),
            });
        }
    }
    best
}

fn preserve_case(original: &str, replacement: &str) -> String {
    let letter = Regex::new(r"\p{L}").ok();
    let is_letter = |c: &char| {
        letter
            .as_ref()
            .is_some_and(|l| l.is_match(c.encode_utf8(&mut [0; 4])))
    };
    let letters: Vec<char> = original.chars().filter(is_letter).collect();
    let upper = |c: char| c.to_uppercase().eq(std::iter::once(c));
    if !letters.is_empty() && letters.iter().all(|c| upper(*c)) {
        return replacement.to_uppercase();
    }
    // A term with its own capitals (iOS, macOS) keeps its spelling.
    if letters.first().is_some_and(|c| upper(*c)) && replacement == replacement.to_lowercase() {
        let mut rest = replacement.chars();
        if let Some(first) = rest.next() {
            return first.to_uppercase().chain(rest).collect();
        }
    }
    replacement.to_string()
}

struct Fuzzy {
    keys: Vec<Key>,
    token: Regex,
    word_char: Regex,
    valid: Regex,
    space: Regex,
}

impl Fuzzy {
    fn new(words: &[String]) -> Option<Self> {
        let keys = keys_of(words);
        if keys.is_empty() {
            return None;
        }
        let letter = format!(r"[[\p{{L}}\p{{M}}\p{{N}}]--[{UNSPACED}]]");
        Some(Self {
            keys,
            token: Regex::new(&format!(r"{letter}(?:[^\s{UNSPACED}]*{letter})?")).ok()?,
            word_char: Regex::new(&format!(
                r"^[[\p{{L}}\p{{M}}\p{{N}}\p{{Pc}}]--[{UNSPACED}]]$"
            ))
            .ok()?,
            valid: Regex::new(r"^[\p{L}\p{M}\p{N}'’-]+$").ok()?,
            space: Regex::new(r"^[\t\p{Zs}]+$").ok()?,
        })
    }

    fn is_word(&self, c: Option<char>) -> bool {
        c.is_some_and(|c| self.word_char.is_match(c.encode_utf8(&mut [0; 4])))
    }

    fn apply(
        &self,
        text: &str,
        cache: &mut HashMap<String, Option<(String, f64, String)>>,
    ) -> String {
        // Surrounding punctuation stays in the source; only horizontal space joins words.
        let tokens: Vec<(usize, usize)> = self
            .token
            .find_iter(text)
            .filter(|found| self.valid.is_match(found.as_str()))
            .map(|found| (found.start(), found.end()))
            .collect();
        if tokens.is_empty() {
            return text.to_string();
        }
        let joined: Vec<bool> = tokens
            .windows(2)
            .map(|w| self.space.is_match(&text[w[0].1..w[1].0]))
            .collect();
        let mut output = String::new();
        let mut cursor = 0;
        let mut index = 0;
        while index < tokens.len() {
            let mut most = 1;
            let limit = PHRASE_TOKENS.min(tokens.len() - index);
            while most < limit && joined[index + most - 1] {
                most += 1;
            }
            let start = tokens[index].0;
            let mut best: Option<(usize, String, f64, String)> = None;
            for count in (1..=most).rev() {
                let end = tokens[index + count - 1].1;
                if self.is_word(text[..start].chars().next_back())
                    || self.is_word(text[end..].chars().next())
                {
                    continue;
                }
                let phrase = &text[start..end];
                let found = cache
                    .entry(phrase.to_string())
                    .or_insert_with(|| {
                        best_match(phrase, &self.keys).map(|m| (m.word, m.score, m.suffix))
                    })
                    .clone();
                if let Some((word, score, suffix)) = found
                    && best.as_ref().is_none_or(|(best_count, _, best_score, _)| {
                        score < *best_score || (score == *best_score && count < *best_count)
                    })
                {
                    let exact = score == 0.0;
                    best = Some((count, word, score, suffix));
                    // The longest exact match wins; fuzzy ties go shorter.
                    if exact {
                        break;
                    }
                }
            }
            let Some((count, word, _, suffix)) = best else {
                index += 1;
                continue;
            };
            let end = tokens[index + count - 1].1;
            output.push_str(&text[cursor..start]);
            output.push_str(&preserve_case(&text[start..end - suffix.len()], &word));
            output.push_str(&suffix);
            cursor = end;
            index += count;
        }
        output.push_str(&text[cursor..]);
        output
    }
}

/// The pattern finding every spelling, and the terms they stand for, as written
/// and with apostrophes folded.
type Dictionary = (Lookaround, HashMap<String, String>, HashMap<String, String>);

/// Rewrites aliases to their preferred spelling and fuzzy-matches `words`.
pub struct Corrector {
    fuzzy: Option<Fuzzy>,
    dictionary: Option<Dictionary>,
}

impl Corrector {
    pub fn new(words: &[String], dictionary: &[Word]) -> Self {
        let mut spellings: Vec<(&str, &str)> = dictionary
            .iter()
            .flat_map(|entry| {
                std::iter::once(&entry.term)
                    .chain(&entry.aliases)
                    .map(|spelling| (spelling.as_str(), entry.term.as_str()))
            })
            .collect();
        spellings.sort_by_key(|(spelling, _)| std::cmp::Reverse(length(spelling)));
        let fold = |value: &str| value.replace('’', "'");
        let mut lookup = HashMap::new();
        let mut folded = HashMap::new();
        for (spelling, term) in &spellings {
            lookup.insert(spelling.to_lowercase(), term.to_string());
            folded
                .entry(fold(spelling).to_lowercase())
                .or_insert_with(|| term.to_string());
        }
        let mut seen = HashSet::new();
        let branches: Vec<String> = spellings
            .iter()
            .map(|(spelling, _)| regex::escape(spelling).replace(['\'', '’'], "['’]"))
            .filter(|branch| seen.insert(branch.clone()))
            .collect();
        let pattern = (!branches.is_empty())
            .then(|| {
                let word = format!(r"[[\p{{L}}\p{{M}}\p{{N}}\p{{Pc}}]--[{UNSPACED}]]");
                Lookaround::new(&format!(
                    "(?i)(?<!{word})(?:{})(?!{word})",
                    branches.join("|")
                ))
                .ok()
            })
            .flatten();
        Self {
            fuzzy: Fuzzy::new(words),
            dictionary: pattern.map(|pattern| (pattern, lookup, folded)),
        }
    }

    pub fn correct(&self, text: &str) -> String {
        let mut cache = HashMap::new();
        let mut fuzzy = |part: &str| match &self.fuzzy {
            Some(fuzzy) => fuzzy.apply(part, &mut cache),
            None => part.to_string(),
        };
        let Some((pattern, lookup, folded)) = &self.dictionary else {
            return fuzzy(text);
        };
        let mut output = String::new();
        let mut cursor = 0;
        for found in pattern.find_iter(text).map_while(Result::ok) {
            output.push_str(&fuzzy(&text[cursor..found.start()]));
            let matched = found.as_str().to_lowercase();
            output.push_str(
                lookup
                    .get(&matched)
                    .or_else(|| folded.get(&matched.replace('’', "'")))
                    .map_or(found.as_str(), String::as_str),
            );
            cursor = found.end();
        }
        output.push_str(&fuzzy(&text[cursor..]));
        output
    }
}

/// What a cloud transcript goes through: aliases, then filler removal.
pub fn finish_cloud_text(text: &str, options: &super::options::Options, language: &str) -> String {
    let corrected = Corrector::new(&[], &options.words).correct(text);
    let text = if options.remove_filler_words {
        remove_filler_words(
            &corrected,
            Some(language),
            options.correction_word.as_deref(),
        )
    } else {
        corrected
    };
    text.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(term: &str, aliases: &[&str]) -> Word {
        Word {
            term: term.into(),
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
        }
    }

    // Expected values are what the Node functions return for the same input.
    #[test]
    fn corrections_match_node() {
        let words = ["Ocean".to_string(), "Kubernetes".to_string()];
        let corrector = Corrector::new(&words, &[]);
        assert_eq!(
            corrector.correct("deploy ocen to kubernetis, then OCEAN's tests"),
            "deploy Ocean to Kubernetes, then OCEAN's tests"
        );
        let aliases = Corrector::new(&[], &[word("Ocean", &["oh shun", "o’shin"])]);
        assert_eq!(
            aliases.correct("open Oh Shun and o'shin, not ohshunned"),
            "open Ocean and Ocean, not ohshunned"
        );
    }

    #[test]
    fn filler_words_match_node() {
        assert_eq!(
            remove_filler_words("Um, so uh we ship, hmm. umbrella", Some("en"), None),
            "so we ship. umbrella"
        );
        assert_eq!(
            remove_filler_words("make it um sorry two", Some("de"), Some("sorry")),
            "make it um sorry two"
        );
        assert_eq!(
            remove_filler_words("We ship tomorrow, um.", Some("en"), None),
            "We ship tomorrow."
        );
        assert_eq!(remove_filler_words("Wait, uh?", Some("en"), None), "Wait?");
        assert_eq!(
            remove_filler_words("Open hmm.ai now", Some("en"), None),
            "Open hmm.ai now"
        );
    }
}
