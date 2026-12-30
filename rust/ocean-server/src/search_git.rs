//! Node's `searchContentsWithGit`: `git grep` answers content searches while the
//! content index is still reading the project's files.

use std::{
    collections::{HashMap, HashSet},
    fs,
    sync::{Condvar, Mutex, PoisonError},
    time::Duration,
};

use ocean_git::{GitOutput, ProcessGitOptions, run_process_git_with_options};
use regex::Regex;
use serde_json::{Value, json};

use crate::{
    ignore_file::{Decider, Decision},
    search::Index,
    search_content::{
        Query, byte_of, can_prefilter, filter_word, fold_case, folds_case, utf16, whole_word_range,
        word_ranges,
    },
};

const MAX_PER_FILE: usize = 100;
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// Node sets no limit on this listing; one this long is not searched with git.
const MAX_LISTING_BYTES: usize = 64 * 1024 * 1024;
/// Git reads a whole file into memory before `-I` can tell that it is binary,
/// and `fff` leaves out files over this size.
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Every left-out file is named on git's command line, which Windows caps.
const MAX_PATHSPEC_CHARS: usize = 16_000;
/// `fff`'s cap on a shown line, in the units JavaScript counts.
const LINE_LENGTH: usize = 512;
const CRLF_PREFIX: &str = "(*ANYCRLF)(?m)";

/// Each `git grep` holds up to four files in memory, so four run at a time.
static RUNNING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct Turn;

impl Turn {
    fn take() -> Self {
        let mut running = RUNNING.0.lock().unwrap_or_else(PoisonError::into_inner);
        while *running >= 4 {
            running = RUNNING
                .1
                .wait(running)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *running += 1;
        Self
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *RUNNING.0.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        RUNNING.1.notify_one();
    }
}

fn git(index: &Index, args: &[&str], limit: usize) -> Option<GitOutput> {
    run_process_git_with_options(
        "WorkspaceSearchIndex.gitGrep",
        index.cwd(),
        args,
        ProcessGitOptions {
            timeout: Some(Duration::from_secs(30)),
            max_output_bytes: limit,
            cut_at_limit: true,
            ..ProcessGitOptions::default()
        },
    )
    .ok()
}

/// The pathspecs that keep one pass away from every file over the size cap.
/// `None` when they cannot be listed or would not fit on a command line.
fn oversized(index: &Index, listing: &[&str]) -> Option<Vec<String>> {
    let mut args = vec![
        "-c",
        "core.fsmonitor=false",
        "ls-files",
        "--cached",
        "--others",
        "-z",
    ];
    args.extend_from_slice(listing);
    let found = git(index, &args, MAX_LISTING_BYTES)?;
    if found.code != 0 || found.truncated {
        return None;
    }
    let mut seen = HashSet::new();
    let mut excludes = Vec::new();
    let mut length = 0;
    for relative in String::from_utf8_lossy(&found.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
    {
        // Git reads regular files only and does not follow links.
        let large = seen.insert(relative.to_string())
            && fs::symlink_metadata(index.cwd().join(relative))
                .is_ok_and(|found| found.is_file() && found.len() > MAX_FILE_BYTES);
        if !large {
            continue;
        }
        let exclude = format!(":(exclude,literal){relative}");
        length += utf16(&exclude) + usize::from(!excludes.is_empty());
        if length > MAX_PATHSPEC_CHARS {
            return None;
        }
        excludes.push(exclude);
    }
    Some(excludes)
}

#[derive(Clone)]
struct Pass {
    extra: Option<&'static str>,
    pathspecs: Vec<String>,
}

struct Passes {
    main: Pass,
    /// Paths a `.ignore` includes again, which git's own excludes cannot say.
    reincluded: Option<Pass>,
}

fn plan(index: &Index) -> Option<Passes> {
    let mut pathspecs = oversized(index, &["--exclude-standard"])?;
    if !pathspecs.is_empty() {
        pathspecs.insert(0, ".".to_string());
    }
    let main = Pass {
        extra: None,
        pathspecs,
    };
    let mut reincluded: Vec<String> = index
        .ignored()
        .reincluded
        .iter()
        .map(|path| format!(":(literal){path}"))
        .collect();
    if reincluded.is_empty() {
        return Some(Passes {
            main,
            reincluded: None,
        });
    }
    let mut listing = vec!["--"];
    listing.extend(reincluded.iter().map(String::as_str));
    let excludes = oversized(index, &listing)?;
    reincluded.extend(excludes);
    Some(Passes {
        main,
        reincluded: Some(Pass {
            extra: Some("--no-exclude-standard"),
            pathspecs: reincluded,
        }),
    })
}

struct Options {
    regex: bool,
    ignore_case: bool,
    only_matching: bool,
    whole_word: bool,
}

struct Output {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
    truncated: bool,
}

fn grep_pass(index: &Index, pattern: &str, options: &Options, pass: &Pass) -> Option<Output> {
    let per_file = (MAX_PER_FILE + 1).to_string();
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "grep.column=false",
        "-c",
        "grep.fullName=false",
        "-c",
        "grep.threads=4",
        "-c",
        "submodule.recurse=false",
        "grep",
        "--untracked",
    ];
    args.extend(pass.extra);
    args.extend(["--no-color", "-I", "-n", "-z", "-m", &per_file]);
    if options.only_matching {
        args.extend(["-o", "--column"]);
    }
    if options.ignore_case {
        args.push("-i");
    }
    if options.whole_word {
        args.push("-w");
    }
    args.extend([if options.regex { "-P" } else { "-F" }, "-e", pattern]);
    if !pass.pathspecs.is_empty() {
        args.push("--");
        args.extend(pass.pathspecs.iter().map(String::as_str));
    }
    let _turn = Turn::take();
    let found = git(index, &args, MAX_OUTPUT_BYTES)?;
    Some(Output {
        code: found.code,
        stderr: found.stderr_lossy(),
        stdout: found.stdout,
        truncated: found.truncated,
    })
}

fn run(index: &Index, pattern: &str, options: &Options, passes: &Passes) -> Option<Output> {
    let mut main = grep_pass(index, pattern, options, &passes.main)?;
    // A cut-off first pass ends mid-record, so nothing can follow it.
    let Some(second) = &passes.reincluded else {
        return Some(main);
    };
    if main.code > 1 || main.truncated {
        return Some(main);
    }
    let found = grep_pass(index, pattern, options, second)?;
    if found.code > 1 {
        return Some(found);
    }
    main.code = main.code.min(found.code);
    main.stdout.extend(found.stdout);
    main.truncated = found.truncated;
    Some(main)
}

/// `git grep -z` records: NUL-ended fields, which may hold newlines, then a
/// line-ended text.
fn records(stdout: &str, fields: usize, truncated: bool) -> Vec<Vec<&str>> {
    let mut rest = stdout;
    let mut found = Vec::new();
    while !rest.is_empty() {
        let mut record = Vec::with_capacity(fields);
        while record.len() + 1 < fields {
            let Some((field, after)) = rest.split_once('\0') else {
                return found;
            };
            record.push(field);
            rest = after;
        }
        let Some((line, after)) = rest.split_once('\n') else {
            if !truncated {
                record.push(rest);
                found.push(record);
            }
            break;
        };
        record.push(line);
        found.push(record);
        rest = after;
    }
    found
}

/// Where a line's matches are, from git's column and matched texts, in the
/// units JavaScript counts.
fn locate(line: &str, column: usize, texts: &[String]) -> Vec<(usize, usize)> {
    let units: Vec<u16> = line.encode_utf16().collect();
    let index = |byte: usize| {
        utf16(&String::from_utf8_lossy(
            &line.as_bytes()[..byte.min(line.len())],
        ))
    };
    let first = index(column.saturating_sub(1));
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for text in texts {
        let wanted: Vec<u16> = text.encode_utf16().collect();
        let from = ranges
            .last()
            .map_or(first, |range| range.1)
            .min(units.len());
        let start = if wanted.is_empty() {
            Some(from)
        } else {
            units[from..]
                .windows(wanted.len())
                .position(|window| window == wanted.as_slice())
                .map(|at| from + at)
        };
        match start {
            Some(start) => ranges.push((start, start + wanted.len())),
            // Git outside a UTF-8 locale can match part of a character.
            None if ranges.is_empty() => {
                ranges.push((first, index(column.saturating_sub(1) + text.len())));
            }
            None => break,
        }
    }
    ranges
}

/// `fff` leaves out what `.ignore` files exclude; the nearest one that matches
/// a path or one of its folders decides.
fn excluded(
    decider: &mut Decider<'_>,
    folders: &mut HashMap<String, bool>,
    relative: &str,
) -> bool {
    let ends = relative
        .match_indices('/')
        .map(|(at, _)| (at, true))
        .chain([(relative.len(), false)]);
    for (end, folder) in ends {
        let candidate = &relative[..end];
        let known = folder.then(|| folders.get(candidate).copied()).flatten();
        let ignored = known.unwrap_or_else(|| {
            let found = decider.decide(candidate, folder) == Some(Decision::Ignored);
            if folder {
                folders.insert(candidate.to_string(), found);
            }
            found
        });
        if ignored {
            return true;
        }
    }
    false
}

/// `None` when git cannot search this folder (not a repository, no git, no PCRE
/// for a regex), or cannot answer the query as the index would. `query` is the
/// one searched for and `typed` the one the person wrote.
pub(crate) fn search(index: &Index, query: &Query<'_>, typed: &Query<'_>) -> Option<Value> {
    // Git would search a filter word (`src/ foo`) as text.
    let words: Vec<&str> = query.query.split_whitespace().collect();
    if words.len() > 1 && words.iter().any(|word| filter_word(word)) {
        return None;
    }
    let passes = plan(index)?;
    let prefilter = can_prefilter(typed.query, typed.whole_word, typed.use_regex);
    // Git's -i follows the host locale, so accented letters are spelled out.
    let folded = (!query.use_regex && !query.case_sensitive && folds_case(query.query))
        .then(|| fold_case(query.query));
    let mut options = Options {
        regex: query.use_regex || folded.is_some(),
        ignore_case: !query.case_sensitive && folded.is_none(),
        only_matching: false,
        whole_word: prefilter,
    };
    // Git hands a CRLF line to PCRE2 with its `\r`, so `$` needs to know.
    let pattern = if query.use_regex && !query.query.starts_with("(*") {
        format!("{CRLF_PREFIX}{}", query.query)
    } else {
        query.query.to_string()
    };
    let mut regex_mode = query.use_regex;
    let mut fallback: Option<String> = None;
    let mut result = run(
        index,
        folded.as_deref().unwrap_or(&pattern),
        &options,
        &passes,
    )?;
    if regex_mode && result.code == 128 {
        let lower = result.stderr.to_lowercase();
        if lower.contains("use_libpcre") || lower.contains("perl-compatible") {
            return None;
        }
        // `fff` searches an invalid pattern as text and says why.
        let first = result.stderr.trim().split('\n').next().unwrap_or_default();
        let first = if first.is_empty() {
            "Invalid regex"
        } else {
            first
        };
        fallback = Some(first.replacen(CRLF_PREFIX, "", 1));
        regex_mode = false;
        options.regex = false;
        result = run(index, query.query, &options, &passes)?;
    }
    if result.code > 1 {
        return None;
    }
    let valid = std::str::from_utf8(&result.stdout).is_ok();
    let stdout = String::from_utf8_lossy(&result.stdout);

    // Per line: the first match's byte column and every match's text.
    let mut found_ranges: HashMap<(String, String), (usize, Vec<String>)> = HashMap::new();
    let mut ranges_truncated = false;
    if regex_mode && result.code == 0 {
        let mut narrowed = None;
        // Only a complete, lossless single pass names every file needing ranges.
        if passes.reincluded.is_none() && !result.truncated && valid {
            let mut seen = HashSet::new();
            let mut pathspecs: Vec<String> = records(&stdout, 3, false)
                .iter()
                .filter_map(|record| record.first().copied())
                .filter(|file| !file.is_empty() && seen.insert(*file))
                .map(|file| format!(":(literal){file}"))
                .collect();
            let files = pathspecs.len();
            pathspecs.extend(
                passes
                    .main
                    .pathspecs
                    .iter()
                    .filter(|spec| *spec != ".")
                    .cloned(),
            );
            let length: usize = pathspecs
                .iter()
                .map(|spec| utf16(spec) + 1)
                .sum::<usize>()
                .saturating_sub(1);
            if files > 0 && length <= MAX_PATHSPEC_CHARS {
                narrowed = Some(Passes {
                    main: Pass {
                        extra: passes.main.extra,
                        pathspecs,
                    },
                    reincluded: None,
                });
            }
        }
        // Ranges come from git too: the person's pattern could backtrack
        // without bound elsewhere.
        options.only_matching = true;
        let ranges = run(
            index,
            &pattern,
            &options,
            narrowed.as_ref().unwrap_or(&passes),
        )?;
        // Without ranges, whole-word filtering would report no matches.
        if ranges.code > 1 {
            return None;
        }
        ranges_truncated = ranges.truncated;
        if ranges.code == 0 {
            let text = String::from_utf8_lossy(&ranges.stdout);
            for record in records(&text, 4, ranges.truncated) {
                let [file, line, column, matched] = record[..] else {
                    continue;
                };
                found_ranges
                    .entry((file.to_string(), line.to_string()))
                    .or_insert_with(|| (column.parse().unwrap_or(1), Vec::new()))
                    .1
                    .push(matched.to_string());
            }
        }
    }
    let literal = if regex_mode {
        None
    } else {
        let pattern = match &folded {
            Some(folded) => folded.clone(),
            None if query.case_sensitive => regex::escape(query.query),
            None => format!("(?i){}", regex::escape(query.query)),
        };
        Some(Regex::new(&pattern).ok()?)
    };

    let mut decider = Decider::new(index.cwd());
    let mut folders = HashMap::new();
    let mut matches: Vec<Value> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut capped = false;
    let mut cut_off = false;
    let mut previous: Option<&str> = None;
    let mut candidates = 0;
    let mut hidden = false;
    for record in records(&stdout, 3, result.truncated) {
        let [file, number, raw] = record[..] else {
            continue;
        };
        if previous != Some(file) {
            previous = Some(file);
            candidates = 0;
            // Git may walk through a junction, so the file is followed too.
            hidden = excluded(&mut decider, &mut folders, file) || index.kept_out(file);
        }
        if hidden {
            continue;
        }
        let key = (file.to_string(), number.to_string());
        // Lines past the cut-off of a ranges run have none; stop there.
        if ranges_truncated && !found_ranges.contains_key(&key) {
            cut_off = true;
            break;
        }
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let mut units = 0;
        let content: String = line
            .chars()
            .take_while(|c| {
                units += c.len_utf16();
                units <= LINE_LENGTH
            })
            .collect();
        let ranges: Vec<(usize, usize)> = match &literal {
            Some(literal) => {
                let searched = if query.whole_word { line } else { &content };
                let found = if query.whole_word {
                    word_ranges(searched, Some(literal))
                } else {
                    literal
                        .find_iter(searched)
                        .map(|found| (found.start(), found.end()))
                        .collect()
                };
                found
                    .into_iter()
                    .map(|(start, end)| (utf16(&searched[..start]), utf16(&searched[..end])))
                    .collect()
            }
            None => {
                let length = utf16(line);
                // A match can take in the `\r`, which `line` leaves out.
                found_ranges
                    .get(&key)
                    .map(|(column, texts)| locate(raw, *column, texts))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|(start, _)| *start < length)
                    .map(|(start, end)| (start, end.min(length)))
                    .filter(|(start, end)| {
                        !query.whole_word
                            || whole_word_range(line, byte_of(line, *start), byte_of(line, *end))
                    })
                    .collect()
            }
        };
        let taken = counts.get(file).copied().unwrap_or_default();
        // Git's -w takes non-ASCII letters for separators. If rejected rows used
        // up -m, only the index can check the rest of the file.
        candidates += 1;
        if prefilter
            && candidates == MAX_PER_FILE + 1
            && (ranges.is_empty() || taken < MAX_PER_FILE)
        {
            return None;
        }
        if query.whole_word && ranges.is_empty() {
            continue;
        }
        if taken >= MAX_PER_FILE {
            capped = true;
            continue;
        }
        counts.insert(file.to_string(), taken + 1);
        let shown = utf16(&content);
        matches.push(json!({
            "path": file,
            "lineNumber": number.parse::<u64>().unwrap_or_default(),
            "lineContent": content,
            "matchRanges": ranges
                .iter()
                .filter(|(_, end)| *end <= shown)
                .map(|(start, end)| json!({"start": start, "end": end}))
                .collect::<Vec<_>>(),
        }));
        if matches.len() > query.limit {
            break;
        }
    }
    let truncated = matches.len() > query.limit || capped || result.truncated || cut_off;
    matches.truncate(query.limit);
    let mut answer = json!({"matches": matches, "truncated": truncated});
    if let Some(error) = fallback {
        answer["regexFallbackError"] = error.into();
    }
    Some(answer)
}
