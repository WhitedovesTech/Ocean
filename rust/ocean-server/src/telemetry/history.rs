//! `buildResourceTelemetryHistory`: the monitor's kept samples as buckets and a
//! summary of each process.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::{
    format_ms_iso,
    model::{self, Counters, Desktop, Identity, Previous, Process, Snapshot},
};

const MAX_WINDOW_MS: i64 = 60 * 60_000;

/// The window and bucket a request is answered with.
pub fn normalize(window_ms: i64, bucket_ms: i64) -> (i64, i64) {
    let window = window_ms.clamp(1_000, MAX_WINDOW_MS);
    (window, bucket_ms.clamp(1_000, window))
}

struct Aggregate {
    at: i64,
    cpu_percent: f64,
    rss_bytes: i64,
    count: usize,
    io_read: i64,
    io_write: i64,
}

struct Summary {
    first_seen_at: i64,
    latest: Process,
    cpu_percent_total: f64,
    max_cpu_percent: f64,
    cpu_time_ms: i64,
    peak_rss: i64,
    io_read: i64,
    io_write: i64,
    samples: i64,
}

fn aligned(millis: i64, bucket: i64) -> i64 {
    millis.div_euclid(bucket) * bucket
}

/// A bucket with where it starts.
struct Bucket {
    started_at: i64,
    value: Value,
}

fn buckets(samples: &[Aggregate], now: i64, bucket: i64, start: i64) -> Vec<Bucket> {
    let mut found = Vec::new();
    let mut index = 0;
    let mut started = start;
    while started < now {
        let ended = now.min(aligned(started, bucket) + bucket);
        let last = ended == now;
        while index < samples.len() && samples[index].at < started {
            index += 1;
        }
        let (mut count, mut cpu_total) = (0_i64, 0.0);
        let (mut max_cpu, mut max_rss, mut max_count) = (0.0_f64, 0_i64, 0_usize);
        let (mut io_read, mut io_write) = (0_i64, 0_i64);
        while let Some(sample) = samples.get(index) {
            if last && sample.at > ended || !last && sample.at >= ended {
                break;
            }
            count += 1;
            cpu_total += sample.cpu_percent;
            max_cpu = max_cpu.max(sample.cpu_percent);
            max_rss = max_rss.max(sample.rss_bytes);
            max_count = max_count.max(sample.count);
            io_read += sample.io_read;
            io_write += sample.io_write;
            index += 1;
        }
        let average = if count == 0 {
            0.0
        } else {
            cpu_total / count as f64
        };
        found.push(Bucket {
            started_at: started,
            value: json!({
                "startedAt": format_ms_iso(started),
                "endedAt": format_ms_iso(ended),
                "avgCpuPercent": average,
                "maxCpuPercent": max_cpu,
                "maxRssBytes": max_rss,
                "ioReadBytes": io_read,
                "ioWriteBytes": io_write,
                "maxProcessCount": max_count,
            }),
        });
        started = ended;
    }
    found
}

pub struct Input<'a> {
    pub read_at: i64,
    pub window_ms: i64,
    pub bucket_ms: i64,
    pub since: Option<i64>,
    pub server_pid: u32,
    pub sidecar_pid: Option<u32>,
    pub desktop: Option<&'a Desktop>,
    pub snapshots: Vec<Snapshot>,
}

/// The parts of a history; the caller adds what says how it was read.
pub struct History {
    pub window_ms: i64,
    pub bucket_ms: i64,
    pub retained_samples: usize,
    pub buckets: Vec<Value>,
    /// The same buckets counting the server's own processes only.
    pub backend_buckets: Vec<Value>,
    /// Busiest first.
    pub processes: Vec<Value>,
    pub incremental: bool,
}

fn is_backend(category: &str) -> bool {
    matches!(
        category,
        "server" | "server-child" | "provider-root" | "terminal-root"
    )
}

pub fn build(input: Input<'_>) -> History {
    let read_at = input.read_at;
    let (window_ms, bucket_ms) = normalize(input.window_ms, input.bucket_ms);
    let window_start = read_at - window_ms;
    let mut snapshots: Vec<Snapshot> = input
        .snapshots
        .into_iter()
        .filter(|snapshot| snapshot.sampled_at_unix_ms <= read_at)
        .collect();
    snapshots.sort_by_key(|snapshot| snapshot.sampled_at_unix_ms);
    let first_inside = snapshots
        .iter()
        .take_while(|snapshot| snapshot.sampled_at_unix_ms < window_start)
        .count();
    // The sample before the window is the baseline of its first change.
    let preceded = first_inside > 0;
    let start = first_inside - usize::from(preceded);
    let used = &snapshots[start..];
    let inside = snapshots.len() - first_inside;
    let earliest = used.first().map(|s| s.sampled_at_unix_ms);
    let latest = used.last().map(|s| s.sampled_at_unix_ms);
    let continuous = inside > 0
        && used
            .windows(2)
            .all(|pair| pair[1].sequence == pair[0].sequence + 1);
    let explicit = used.iter().all(|s| s.external_processes.is_some());
    let fallback_roots: HashMap<u32, Option<i64>> = input
        .desktop
        .map(|desktop| {
            let started = desktop
                .electron_processes
                .iter()
                .find(|metric| metric.pid == desktop.electron_pid)
                .map(|metric| metric.creation_time_ms);
            HashMap::from([(desktop.electron_pid, started)])
        })
        .unwrap_or_default();
    let baseline_horizon = earliest.unwrap_or(window_start);
    let uncovered_end = earliest
        .filter(|_| !preceded)
        .map(|earliest| aligned(earliest, bucket_ms));
    let latest_slot = latest.map(|latest| aligned(latest, bucket_ms));
    let mut recomputed = HashSet::from([aligned(window_start, bucket_ms)]);

    let mut all = Vec::new();
    let mut backend = Vec::new();
    let mut order: Vec<Identity> = Vec::new();
    let mut summaries: HashMap<Identity, Summary> = HashMap::new();
    let mut process_samples = 0;
    let mut previous = Previous::new();
    let mut previous_at: Option<i64> = None;
    for snapshot in used {
        let at = snapshot.sampled_at_unix_ms;
        // How much of the change since the baseline falls inside the window.
        let fraction = match previous_at {
            Some(before) if before < window_start && at > before => {
                ((at - window_start) as f64 / (at - before) as f64).clamp(0.0, 1.0)
            }
            _ => 1.0,
        };
        previous_at = Some(at);
        let roots: HashMap<u32, Option<i64>> = snapshot.external_processes.as_ref().map_or_else(
            || fallback_roots.clone(),
            |external| {
                external
                    .iter()
                    .map(|process| (process.pid, process.start_time_ms))
                    .collect()
            },
        );
        let startless = roots.values().any(Option::is_none);
        let in_window = at >= window_start;
        let slot = aligned(at, bucket_ms);
        if in_window && !recomputed.contains(&slot) {
            let near_baseline = at - baseline_horizon <= model::MAX_DELTA_INTERVAL_MS;
            let changed = fraction < 1.0
                || (near_baseline || startless)
                    && snapshot.processes.iter().any(|process| {
                        let identity = Identity {
                            pid: process.pid,
                            start_time_ms: process.start_time_ms,
                        };
                        let state = previous.get(&identity);
                        state.is_none() && near_baseline
                            || roots.get(&process.pid) == Some(&None)
                                && state
                                    .is_none_or(|state| state.process.category != "electron-main")
                    });
            if changed {
                recomputed.insert(slot);
            }
        }
        let merged = model::merge(model::Merge {
            server_pid: input.server_pid,
            sidecar_pid: input.sidecar_pid,
            fallback_sampled_at_ms: at,
            native: Some(snapshot),
            desktop: None,
            electron_roots: &roots,
            previous: &previous,
            counters: Counters::default(),
            update_previous: true,
            accumulate: false,
        });
        // A process absent from this sample keeps its baseline.
        previous.extend(merged.previous);
        if !in_window {
            continue;
        }
        let scaled = |value: i64| {
            if fraction == 1.0 {
                value
            } else {
                (value as f64 * fraction).round() as i64
            }
        };
        let mut totals = Aggregate {
            at,
            cpu_percent: 0.0,
            rss_bytes: 0,
            count: 0,
            io_read: 0,
            io_write: 0,
        };
        let mut own = Aggregate { ..totals };
        for delta in &merged.deltas {
            let process = &delta.process;
            let (cpu_time, read, write) = (
                scaled(delta.cpu_time_ms),
                scaled(delta.io_read_bytes),
                scaled(delta.io_write_bytes),
            );
            totals.cpu_percent += process.cpu_percent;
            totals.rss_bytes += process.resident_bytes;
            totals.count += 1;
            totals.io_read += read;
            totals.io_write += write;
            if model::group(process.category) == 0 {
                own.cpu_percent += process.cpu_percent;
                own.rss_bytes += process.resident_bytes;
                own.count += 1;
            }
            if is_backend(process.category) {
                own.io_read += read;
                own.io_write += write;
            }
            process_samples += 1;
            match summaries.get_mut(&process.identity) {
                Some(summary) => {
                    summary.latest = process.clone();
                    summary.cpu_percent_total += process.cpu_percent;
                    summary.max_cpu_percent = summary.max_cpu_percent.max(process.cpu_percent);
                    summary.cpu_time_ms += cpu_time;
                    summary.peak_rss = summary.peak_rss.max(process.resident_bytes);
                    summary.io_read += read;
                    summary.io_write += write;
                    summary.samples += 1;
                }
                None => {
                    order.push(process.identity);
                    summaries.insert(
                        process.identity,
                        Summary {
                            first_seen_at: process.first_seen_at,
                            latest: process.clone(),
                            cpu_percent_total: process.cpu_percent,
                            max_cpu_percent: process.cpu_percent,
                            cpu_time_ms: cpu_time,
                            peak_rss: process.resident_bytes,
                            io_read: read,
                            io_write: write,
                            samples: 1,
                        },
                    );
                }
            }
        }
        all.push(totals);
        backend.push(own);
    }

    let since = input
        .since
        .filter(|since| *since >= window_start && *since <= read_at);
    let tail_start = since.map_or(window_start, |since| {
        window_start.max(aligned(since, bucket_ms))
    });
    let full = buckets(&all, read_at, bucket_ms, window_start);
    let full_backend = buckets(&backend, read_at, bucket_ms, window_start);
    let wanted = |bucket: &Bucket| {
        let slot = aligned(bucket.started_at, bucket_ms);
        uncovered_end.is_some_and(|end| slot <= end)
            || latest_slot.is_some_and(|latest| slot >= latest)
            || recomputed.contains(&slot)
            || bucket.started_at >= tail_start
    };
    let sliced = since.is_some() && continuous && explicit;
    let incremental = sliced && full.iter().any(|bucket| !wanted(bucket));
    let keep = |buckets: Vec<Bucket>| {
        buckets
            .into_iter()
            .filter(|bucket| !incremental || wanted(bucket))
            .map(|bucket| bucket.value)
            .collect::<Vec<_>>()
    };

    let retained_samples = all.len() + process_samples;
    let mut found: Vec<(i64, i64, Value)> = order
        .iter()
        .filter_map(|identity| summaries.get(identity))
        .map(|summary| {
            let latest = &summary.latest;
            let value = json!({
                "identity": latest.identity,
                "ppid": latest.ppid,
                "depth": latest.depth,
                "name": latest.name,
                "command": latest.command,
                "category": latest.category,
                "firstSeenAt": format_ms_iso(summary.first_seen_at),
                "lastSeenAt": format_ms_iso(latest.last_seen_at),
                "currentCpuPercent": latest.cpu_percent,
                "avgCpuPercent": summary.cpu_percent_total / summary.samples as f64,
                "maxCpuPercent": summary.max_cpu_percent,
                "cpuTimeMs": summary.cpu_time_ms,
                "currentRssBytes": latest.resident_bytes,
                "peakRssBytes": summary.peak_rss,
                "ioReadBytes": summary.io_read,
                "ioWriteBytes": summary.io_write,
                "ioSemantics": latest.io_semantics,
                "sampleCount": summary.samples,
            });
            (summary.cpu_time_ms, summary.peak_rss, value)
        })
        .collect();
    found.sort_by_key(|(cpu_time, peak_rss, _)| std::cmp::Reverse((*cpu_time, *peak_rss)));
    History {
        window_ms,
        bucket_ms,
        retained_samples,
        buckets: keep(full),
        backend_buckets: keep(full_backend),
        processes: found.into_iter().map(|(_, _, value)| value).collect(),
        incremental,
    }
}
