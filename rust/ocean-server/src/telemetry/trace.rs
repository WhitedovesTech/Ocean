//! `TraceDiagnostics.ts`: a summary of the local trace files. This server writes
//! none yet; a state folder the Node server used has them.

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};

use super::{format_ms_iso, now_ms};

const MAX_FILES: u32 = 10;
const SLOW_SPAN_MS: f64 = 1_000.0;
const TOP: usize = 10;
const RECENT: usize = 20;
const MAX_DATE_MILLIS: i128 = 8_640_000_000_000_000;

/// The text of a value that is a string with something in it.
fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

fn millis(value: &Value) -> Option<i64> {
    let nanos: i128 = text(value)?.trim().parse().ok()?;
    let millis = nanos / 1_000_000;
    (millis.abs() <= MAX_DATE_MILLIS).then(|| i64::try_from(millis).ok())?
}

#[derive(Default)]
struct Span {
    name: String,
    count: u64,
    failures: u64,
    total: f64,
    max: f64,
}

struct Failure {
    name: String,
    cause: String,
    count: u64,
    last_seen: i64,
    trace: String,
    span: String,
}

/// The best `limit` items, ties in the order they came.
struct Bounded {
    limit: usize,
    /// The greater key comes first.
    items: Vec<(f64, Value)>,
}

impl Bounded {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            items: Vec::new(),
        }
    }

    fn insert(&mut self, key: f64, item: Value) {
        let at = self.items.partition_point(|(other, _)| *other >= key);
        if at < self.limit {
            self.items.insert(at, (key, item));
            self.items.truncate(self.limit);
        }
    }

    fn values(self) -> Vec<Value> {
        self.items.into_iter().map(|(_, item)| item).collect()
    }
}

struct Aggregator {
    records: u64,
    parse_errors: u64,
    failures: u64,
    interruptions: u64,
    slow: u64,
    first: Option<i64>,
    last: Option<i64>,
    spans: Vec<Span>,
    span_at: HashMap<String, usize>,
    common: Vec<Failure>,
    common_at: HashMap<(String, String), usize>,
    latest_failures: Bounded,
    slowest: Bounded,
    logs: Bounded,
    levels: Map<String, Value>,
}

impl Aggregator {
    fn new() -> Self {
        Self {
            records: 0,
            parse_errors: 0,
            failures: 0,
            interruptions: 0,
            slow: 0,
            first: None,
            last: None,
            spans: Vec::new(),
            span_at: HashMap::new(),
            common: Vec::new(),
            common_at: HashMap::new(),
            latest_failures: Bounded::new(RECENT),
            slowest: Bounded::new(TOP),
            logs: Bounded::new(RECENT),
            levels: Map::new(),
        }
    }

    fn line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            self.parse_errors += 1;
            return;
        };
        let (Some(name), Some(trace), Some(span), Some(duration), Some(ended)) = (
            text(&parsed["name"]),
            text(&parsed["traceId"]),
            text(&parsed["spanId"]),
            parsed["durationMs"].as_f64(),
            millis(&parsed["endTimeUnixNano"]),
        ) else {
            self.parse_errors += 1;
            return;
        };
        self.records += 1;
        if let Some(started) = millis(&parsed["startTimeUnixNano"]) {
            self.first = Some(self.first.map_or(started, |first| first.min(started)));
        }
        self.last = Some(self.last.map_or(ended, |last| last.max(ended)));

        let exit = text(&parsed["exit"]["_tag"]);
        let status = &parsed["status"];
        let failed = exit == Some("Failure") || status["code"] == "2";
        let interrupted = exit == Some("Interrupted")
            || parsed["attributes"]["effect.fiber.interrupted"] == true
            || status["code"] == "1" && status["message"] == "Interrupted";
        self.failures += u64::from(failed);
        self.interruptions += u64::from(interrupted);

        let at = *self.span_at.entry(name.to_string()).or_insert_with(|| {
            self.spans.push(Span {
                name: name.to_string(),
                ..Span::default()
            });
            self.spans.len() - 1
        });
        let summary = &mut self.spans[at];
        summary.count += 1;
        summary.total += duration;
        summary.max = summary.max.max(duration);
        summary.failures += u64::from(failed);

        // A subscription's span lasts until the client leaves: not latency.
        let subscription = interrupted
            && text(&parsed["attributes"]["rpc.method"]).is_some_and(crate::ws::is_stream);
        if !subscription {
            self.slow += u64::from(duration >= SLOW_SPAN_MS);
            self.slowest.insert(
                duration,
                json!({
                    "name": name,
                    "durationMs": duration,
                    "endedAt": format_ms_iso(ended),
                    "traceId": trace,
                    "spanId": span,
                }),
            );
        }
        if failed {
            let cause = if exit == Some("Failure") {
                text(&parsed["exit"]["cause"])
            } else {
                text(&status["message"])
            }
            .map_or("Failure", str::trim);
            self.latest_failures.insert(
                ended as f64,
                json!({
                    "name": name,
                    "durationMs": duration,
                    "endedAt": format_ms_iso(ended),
                    "traceId": trace,
                    "spanId": span,
                    "cause": cause,
                }),
            );
            let key = (name.to_string(), cause.to_string());
            match self.common_at.get(&key) {
                Some(at) => {
                    let found = &mut self.common[*at];
                    found.count += 1;
                    if ended > found.last_seen {
                        found.last_seen = ended;
                        found.trace = trace.to_string();
                        found.span = span.to_string();
                    }
                }
                None => {
                    self.common_at.insert(key, self.common.len());
                    self.common.push(Failure {
                        name: name.to_string(),
                        cause: cause.to_string(),
                        count: 1,
                        last_seen: ended,
                        trace: trace.to_string(),
                        span: span.to_string(),
                    });
                }
            }
        }
        for event in parsed["events"].as_array().into_iter().flatten() {
            let Some(level) = text(&event["attributes"]["effect.logLevel"]) else {
                continue;
            };
            let count = self.levels.get(level).and_then(Value::as_u64).unwrap_or(0);
            self.levels.insert(level.to_string(), json!(count + 1));
            if !["warning", "warn", "error", "fatal"].contains(&level.to_lowercase().as_str()) {
                continue;
            }
            let seen = millis(&event["timeUnixNano"]).unwrap_or(ended);
            self.logs.insert(
                seen as f64,
                json!({
                    "spanName": name,
                    "level": level,
                    "message": text(&event["name"]).map_or("Log event", str::trim),
                    "seenAt": format_ms_iso(seen),
                    "traceId": trace,
                    "spanId": span,
                }),
            );
        }
    }
}

fn some(value: impl Into<Value>) -> Value {
    json!({"_tag": "Some", "value": value.into()})
}

fn optional(value: Option<impl Into<Value>>) -> Value {
    value.map_or_else(|| json!({"_tag": "None"}), some)
}

/// The rotated files, oldest first, then the current one.
fn paths(trace: &Path) -> Vec<PathBuf> {
    (1..=MAX_FILES)
        .rev()
        .map(|index| {
            let mut path = trace.as_os_str().to_owned();
            path.push(format!(".{index}"));
            PathBuf::from(path)
        })
        .chain([trace.to_path_buf()])
        .collect()
}

/// `false` for a file that is not there.
fn read_lines(path: &Path, each: &mut impl FnMut(&str)) -> std::io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(true);
        }
        let text = String::from_utf8_lossy(&line);
        each(text.trim_end_matches(['\n', '\r']));
    }
}

/// `server.getTraceDiagnostics` for the trace file in `logs`. Reads the files,
/// so call it from a blocking worker.
pub fn read(logs: &Path) -> Value {
    let trace = logs.join("server.trace.ndjson");
    let scanned = paths(&trace);
    let mut found = false;
    let mut failure = None;
    let mut aggregator = Aggregator::new();
    for path in &scanned {
        match read_lines(path, &mut |line| aggregator.line(line)) {
            Ok(exists) => found |= exists,
            Err(_) => {
                failure.get_or_insert_with(|| {
                    json!({
                        "kind": "trace-file-read-failed",
                        "message": format!("Failed to read local trace file '{}'.", path.display()),
                    })
                });
            }
        }
    }
    let partial = found && failure.is_some();
    if !found {
        aggregator = Aggregator::new();
        failure.get_or_insert_with(|| {
            json!({
                "kind": "trace-file-not-found",
                "message": "No local trace files were found.",
            })
        });
    }
    let mut spans = std::mem::take(&mut aggregator.spans);
    spans.sort_by(|a, b| b.count.cmp(&a.count).then(b.max.total_cmp(&a.max)));
    let mut common = std::mem::take(&mut aggregator.common);
    common.sort_by(|a, b| b.count.cmp(&a.count).then(b.last_seen.cmp(&a.last_seen)));
    json!({
        "traceFilePath": trace.to_string_lossy(),
        "scannedFilePaths": scanned
            .iter()
            .map(|path| path.to_string_lossy())
            .collect::<Vec<_>>(),
        "readAt": format_ms_iso(now_ms()),
        "recordCount": aggregator.records,
        "parseErrorCount": aggregator.parse_errors,
        "firstSpanAt": optional(aggregator.first.map(format_ms_iso)),
        "lastSpanAt": optional(aggregator.last.map(format_ms_iso)),
        "failureCount": aggregator.failures,
        "interruptionCount": aggregator.interruptions,
        "slowSpanThresholdMs": SLOW_SPAN_MS as u64,
        "slowSpanCount": aggregator.slow,
        "logLevelCounts": aggregator.levels,
        "topSpansByCount": spans
            .into_iter()
            .take(TOP)
            .map(|span| {
                json!({
                    "name": span.name,
                    "count": span.count,
                    "failureCount": span.failures,
                    "totalDurationMs": span.total,
                    "averageDurationMs": span.total / span.count as f64,
                    "maxDurationMs": span.max,
                })
            })
            .collect::<Vec<_>>(),
        "slowestSpans": aggregator.slowest.values(),
        "commonFailures": common
            .into_iter()
            .take(TOP)
            .map(|failure| {
                json!({
                    "name": failure.name,
                    "cause": failure.cause,
                    "count": failure.count,
                    "lastSeenAt": format_ms_iso(failure.last_seen),
                    "traceId": failure.trace,
                    "spanId": failure.span,
                })
            })
            .collect::<Vec<_>>(),
        "latestFailures": aggregator.latest_failures.values(),
        "latestWarningAndErrorLogs": aggregator.logs.values(),
        "partialFailure": if partial { some(true) } else { json!({"_tag": "None"}) },
        "error": optional(failure),
    })
}
