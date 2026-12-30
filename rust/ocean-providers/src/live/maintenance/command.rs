//! Running an update command, as `providerMaintenanceRunner.ts` does: no input,
//! no time limit (a killed installer leaves the program half replaced), sampled
//! progress and the first of what it prints.

use std::{sync::LazyLock, time::Duration};

use regex_lite::Regex;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    sync::mpsc,
};

use super::{
    super::{child, env::Environment, process::resolve_program},
    UpdateAction,
};

const OUTPUT_MAX_BYTES: usize = 10_000;
/// Every progress update resends the provider list to all clients.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const PROGRESS_MAX_LENGTH: usize = 200;
/// An installer may write for minutes without a line ending.
const PARTIAL_LINE_MAX_LENGTH: usize = 4_096;

pub struct Outcome {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

static CURSOR_HOME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1b\[(?:0*1?G|999D)").ok());
static UNFINISHED_ESCAPE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\x1b(?:\[[0-9]*)?$").ok());
static ESCAPES: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\][^\x07\x1b]*(?:\x07|\x1b\\)|\[[0-?]*[ -/]*[@-~]|[ -/]*[0-~])").ok()
});

/// Node's `String.length` and `slice` count UTF-16 units.
fn head(text: &str, units: usize) -> &str {
    let mut seen = 0;
    for (at, c) in text.char_indices() {
        seen += c.len_utf16();
        if seen > units {
            return &text[..at];
        }
    }
    text
}

/// Splits what was read into whole lines and the rest.
fn split_lines(partial: &str, text: &str) -> (Vec<String>, String) {
    let joined = format!("{partial}{text}");
    let joined = match CURSOR_HOME.as_ref() {
        Some(pattern) => pattern.replace_all(&joined, "\r").into_owned(),
        None => joined,
    };
    let joined = joined.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = joined.split('\n').map(String::from).collect();
    let rest = lines.pop().unwrap_or_default();
    let skip = rest.chars().count().saturating_sub(PARTIAL_LINE_MAX_LENGTH);
    (lines, rest.chars().skip(skip).collect())
}

/// One line as it is shown while the command runs.
fn progress_line(line: &str) -> Option<String> {
    if UNFINISHED_ESCAPE
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(line))
    {
        return None;
    }
    let plain = match ESCAPES.as_ref() {
        Some(pattern) => pattern.replace_all(line, ""),
        None => line.into(),
    };
    let text = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    if text.encode_utf16().count() <= PROGRESS_MAX_LENGTH {
        return Some(text);
    }
    Some(format!("{}…", head(&text, PROGRESS_MAX_LENGTH - 1)))
}

/// Keeps the first bytes and reports the newest line of each chunk.
async fn collect(
    mut pipe: impl AsyncRead + Unpin,
    lines: mpsc::UnboundedSender<String>,
) -> std::io::Result<String> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut partial = String::new();
    loop {
        let read = pipe.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        let bytes = &chunk[..read];
        let room = OUTPUT_MAX_BYTES.saturating_sub(kept.len()).min(read);
        kept.extend_from_slice(&bytes[..room]);
        let (whole, rest) = split_lines(&partial, &String::from_utf8_lossy(bytes));
        partial = rest;
        let line = progress_line(&partial)
            .or_else(|| whole.iter().rev().find_map(|line| progress_line(line)));
        if let Some(line) = line {
            let _ = lines.send(line);
        }
    }
    Ok(String::from_utf8_lossy(&kept).into_owned())
}

/// Runs the command to its end. `progress` gets at most one line a second.
pub async fn run_update(
    update: &UpdateAction,
    environment: &Environment,
    mut progress: impl FnMut(String),
) -> Result<Outcome, String> {
    let failed = |detail: String| {
        format!(
            "Failed to run update command {}: {detail}",
            update.executable
        )
    };
    let program = resolve_program(&update.executable, environment);
    if !program.is_file() {
        return Err(failed("the program was not found".into()));
    }
    let child::Started {
        child,
        input,
        output,
        errors,
    } = child::start(&program, &update.args, environment, None)
        .map_err(|error| failed(error.to_string()))?;
    // Nothing answers an update command, so one that reads sees the end.
    drop(input);
    let (lines, mut newest) = mpsc::unbounded_channel();
    let ended = async {
        let (stdout, stderr) = tokio::join!(
            collect(output, lines.clone()),
            collect(errors, lines.clone())
        );
        let code = child.wait().await;
        drop(lines);
        Ok::<_, std::io::Error>(Outcome {
            stdout: stdout?,
            stderr: stderr?,
            code,
        })
    };
    tokio::pin!(ended);
    let mut tick = tokio::time::interval(PROGRESS_INTERVAL);
    let mut pending = None;
    loop {
        tokio::select! {
            biased;
            outcome = &mut ended => {
                return outcome.map_err(|error| error.to_string());
            }
            _ = tick.tick() => {
                if let Some(line) = pending.take() {
                    progress(line);
                }
            }
            Some(line) = newest.recv() => pending = Some(line),
        }
    }
}

/// The command as the progress message names it.
pub fn describe(update: &UpdateAction) -> String {
    let name = update
        .executable
        .rsplit(['\\', '/'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(&update.executable);
    let mut words = vec![name];
    words.extend(update.args.iter().map(String::as_str));
    words.join(" ")
}

/// Standard error, then standard output, for the update's details.
pub fn output(outcome: &Outcome) -> Option<String> {
    let joined = [&outcome.stderr, &outcome.stdout]
        .into_iter()
        .filter(|text| !text.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| head(trimmed, OUTPUT_MAX_BYTES).to_string())
}

fn matches(pattern: &str, line: &str) -> bool {
    Regex::new(pattern).is_ok_and(|pattern| pattern.is_match(line))
}

/// Updaters report on stderr but may follow their error with hints, and npm
/// opens with a code and its details before the error.
fn failure_reason(outcome: &Outcome) -> Option<String> {
    let streams: Vec<Vec<String>> = [&outcome.stderr, &outcome.stdout]
        .into_iter()
        .map(|text| {
            text.replace("\r\n", "\n")
                .split(['\r', '\n'])
                .filter_map(progress_line)
                .collect()
        })
        .collect();
    let stderr = &streams[0];
    let npm = stderr
        .iter()
        .position(|line| matches(r"^npm (?:error|ERR!) code E", line))
        .and_then(|code| {
            stderr[code + 1..].iter().find(|line| {
                !matches(
                    r"^npm (?:error|ERR!)(?: (?:code|syscall|path|dest|errno|file) | A complete log of this run|$)",
                    line,
                )
            })
        });
    let last = |test: &dyn Fn(&str) -> bool| {
        streams
            .iter()
            .find_map(|lines| lines.iter().rev().find(|line| test(line)))
    };
    npm.or_else(|| {
        // An error code such as `EACCES: ` names the failure; `ERROR: ` does not.
        last(&|line| {
            Regex::new(r"\b(E[A-Z]{2,}): ").is_ok_and(|code| {
                code.captures_iter(line)
                    .any(|found| !found[1].starts_with("ERROR"))
            })
        })
    })
    .or_else(|| {
        last(&|line| {
            let lower = line.to_lowercase();
            (lower.contains("error") || lower.contains("fail"))
                && !line.contains("A complete log of this run can be found")
        })
    })
    .or_else(|| streams.iter().find_map(|lines| lines.last()))
    .cloned()
}

pub fn failure_message(outcome: &Outcome) -> String {
    let summary = match outcome.code {
        Some(code) if code != 0 => format!("Update command exited with code {code}"),
        _ => "Update command failed".to_string(),
    };
    match failure_reason(outcome) {
        Some(reason) => format!("{summary}: {reason}"),
        None => format!("{summary}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_npms_error_rather_than_its_code_or_hints() {
        let outcome = Outcome {
            stderr: "npm error code EACCES\nnpm error syscall mkdir\nnpm error Error: permission denied\nnpm error A complete log of this run can be found in: x\n".into(),
            stdout: String::new(),
            code: Some(1),
        };
        assert_eq!(
            failure_message(&outcome),
            "Update command exited with code 1: npm error Error: permission denied"
        );
    }
}
