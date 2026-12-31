//! What Node's `resourceTelemetry/Model.ts` makes of the resource monitor's
//! samples: the process tree, its categories, rates and counters.

use std::collections::{HashMap, HashSet, VecDeque};

use super::format_ms_iso;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_DELTA_INTERVAL_MS: i64 = 30_000;
const ELECTRON_IDENTITY_TOLERANCE_MS: i64 = 2_000;
const PROVIDER_LABELS: [(&str, &str); 7] = [
    ("codex", "codex"),
    ("claude", "claude"),
    ("cursor", "cursor"),
    ("opencode", "opencode"),
    ("grok", "grok"),
    ("antigravity", "antigravity"),
    ("gemini", "antigravity"),
];

/// One process as the resource monitor reports it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sample {
    pub pid: u32,
    pub ppid: u32,
    pub start_time_ms: i64,
    pub run_time_ms: i64,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub electron_role: Option<String>,
    pub status: String,
    pub cpu_percent: f64,
    pub cpu_time_ms: i64,
    pub resident_bytes: i64,
    pub virtual_bytes: i64,
    pub io_read_bytes: i64,
    pub io_write_bytes: i64,
    pub io_semantics: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalProcess {
    pub pid: u32,
    #[serde(default)]
    pub start_time_ms: Option<i64>,
}

/// One `snapshot` event of the resource monitor.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub sequence: i64,
    pub sampled_at_unix_ms: i64,
    pub collection_duration_micros: i64,
    pub scanned_process_count: i64,
    pub retained_process_count: i64,
    pub inaccessible_process_count: i64,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub external_processes: Option<Vec<ExternalProcess>>,
    pub processes: Vec<Sample>,
}

/// What the desktop app says of one of its own processes.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Metric {
    pub pid: u32,
    pub creation_time_ms: i64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub service_name: Option<String>,
    pub cpu_percent: f64,
    #[serde(default)]
    pub cumulative_cpu_seconds: Option<f64>,
    pub idle_wakeups_per_second: f64,
    pub working_set_bytes: i64,
    pub peak_working_set_bytes: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Desktop {
    pub sampled_at_unix_ms: i64,
    pub electron_pid: u32,
    pub power: Value,
    #[serde(default)]
    pub speed_limit_percent: Option<f64>,
    pub electron_processes: Vec<Metric>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub pid: u32,
    pub start_time_ms: i64,
}

/// A `ResourceTelemetryProcess`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Process {
    pub identity: Identity,
    pub ppid: u32,
    pub child_pids: Vec<u32>,
    pub depth: u32,
    pub name: String,
    pub command: String,
    pub status: String,
    pub category: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub electron_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub electron_service_name: Option<String>,
    pub cpu_percent: f64,
    pub cpu_time_ms: i64,
    pub resident_bytes: i64,
    pub peak_resident_bytes: i64,
    pub virtual_bytes: i64,
    pub io_read_bytes: i64,
    pub io_write_bytes: i64,
    pub io_read_bytes_per_second: f64,
    pub io_write_bytes_per_second: f64,
    pub io_semantics: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_wakeups_per_second: Option<f64>,
    pub run_time_ms: i64,
    #[serde(serialize_with = "iso")]
    pub first_seen_at: i64,
    #[serde(serialize_with = "iso")]
    pub last_seen_at: i64,
}

fn iso<S: serde::Serializer>(millis: &i64, to: S) -> Result<S::Ok, S::Error> {
    to.serialize_str(&format_ms_iso(*millis))
}

#[derive(Debug, Clone)]
pub struct State {
    pub process: Process,
    pub sampled_at_ms: i64,
}

pub type Previous = HashMap<Identity, State>;

#[derive(Debug, Clone, Copy, Default)]
pub struct GroupCounters {
    cpu_time_ms: i64,
    io_read_bytes: i64,
    io_write_bytes: i64,
    process_starts: i64,
    process_exits: i64,
}

/// Backend, Electron, the monitor and everything.
pub type Counters = [GroupCounters; 4];

#[derive(Debug, Clone)]
pub struct Delta {
    pub cpu_time_ms: i64,
    pub io_read_bytes: i64,
    pub io_write_bytes: i64,
    pub process: Process,
}

/// `categoryGroup`, as an index into [`Counters`].
pub fn group(category: &str) -> usize {
    if category == "resource-monitor" {
        2
    } else if category.starts_with("electron-") {
        1
    } else {
        0
    }
}

fn script_runtime(name: &str) -> bool {
    let name = name.strip_suffix(".exe").unwrap_or(name);
    matches!(name, "node" | "bun" | "deno")
}

/// Older monitors put arguments in `command`; only names and fixed provider
/// labels are passed on.
fn command_label(name: &str, command: &str) -> String {
    if script_runtime(&name.to_lowercase()) {
        let command = command.to_lowercase();
        if let Some((_, label)) = PROVIDER_LABELS
            .iter()
            .find(|(pattern, _)| command.contains(pattern))
        {
            return (*label).to_string();
        }
    }
    name.to_string()
}

fn electron_category(kind: &str) -> &'static str {
    match kind {
        "Browser" => "electron-main",
        "Tab" => "electron-renderer",
        "GPU" => "electron-gpu",
        _ => "electron-utility",
    }
}

fn inferred_electron_category(sample: &Sample) -> &'static str {
    match sample.electron_role.as_deref() {
        Some("renderer") => return "electron-renderer",
        Some("gpu") => return "electron-gpu",
        _ => {}
    }
    let command = sample.command.to_lowercase();
    if command.contains("--type=renderer") {
        "electron-renderer"
    } else if command.contains("--type=gpu-process") {
        "electron-gpu"
    } else {
        "electron-utility"
    }
}

/// A desktop process the monitor did not see.
fn synthetic(metric: &Metric, sampled_at: i64, previous: Option<&State>) -> Sample {
    let cpu_time_ms = metric.cumulative_cpu_seconds.map_or_else(
        || {
            previous.map_or(0, |previous| {
                let added =
                    (sampled_at - previous.sampled_at_ms) as f64 * metric.cpu_percent / 100.0;
                previous.process.cpu_time_ms + (added.round() as i64).max(0)
            })
        },
        |seconds| ((seconds * 1_000.0).round() as i64).max(0),
    );
    let name = metric
        .name
        .clone()
        .or_else(|| metric.service_name.clone())
        .unwrap_or_else(|| metric.kind.clone());
    Sample {
        pid: metric.pid,
        ppid: 0,
        start_time_ms: metric.creation_time_ms,
        run_time_ms: (sampled_at - metric.creation_time_ms).max(0),
        name: name.clone(),
        command: name,
        electron_role: None,
        status: "Running".into(),
        cpu_percent: metric.cpu_percent,
        cpu_time_ms,
        resident_bytes: metric.working_set_bytes,
        virtual_bytes: 0,
        io_read_bytes: 0,
        io_write_bytes: 0,
        io_semantics: "storage".into(),
    }
}

/// How far `pid` is from a root; absent when no root reaches it.
fn depths(children: &HashMap<u32, Vec<u32>>, roots: &[u32]) -> HashMap<u32, u32> {
    let mut depths = HashMap::new();
    let mut queue: VecDeque<(u32, u32)> = roots.iter().map(|pid| (*pid, 0)).collect();
    while let Some((pid, depth)) = queue.pop_front() {
        if depths.contains_key(&pid) {
            continue;
        }
        depths.insert(pid, depth);
        for child in children.get(&pid).into_iter().flatten() {
            if !depths.contains_key(child) {
                queue.push_back((*child, depth + 1));
            }
        }
    }
    depths
}

fn under(pid: u32, by_pid: &HashMap<u32, Sample>, electron: &HashSet<u32>, server: u32) -> bool {
    let mut visited = HashSet::new();
    let mut current = pid;
    while visited.insert(current) {
        // The backend's children are the backend's, even when Electron started it.
        if current == server {
            return false;
        }
        if electron.contains(&current) {
            return true;
        }
        match by_pid.get(&current) {
            Some(sample) if sample.ppid > 0 && sample.ppid != current => current = sample.ppid,
            _ => return false,
        }
    }
    false
}

fn has_electron_ancestor(
    sample: &Sample,
    by_pid: &HashMap<u32, Sample>,
    electron: &HashSet<u32>,
) -> bool {
    let mut visited = HashSet::new();
    let mut current = sample.ppid;
    while current > 0 && visited.insert(current) {
        if electron.contains(&current) {
            return true;
        }
        match by_pid.get(&current) {
            Some(next) if next.ppid != current => current = next.ppid,
            _ => return false,
        }
    }
    false
}

/// The counter change since the last sample, none over a gap or a reset.
fn delta(current: i64, previous: i64, elapsed: i64) -> i64 {
    if elapsed <= 0 || elapsed > MAX_DELTA_INTERVAL_MS || current < previous {
        0
    } else {
        current - previous
    }
}

struct Placed<'a> {
    category: &'static str,
    child_pids: Vec<u32>,
    depth: u32,
    sampled_at: i64,
    counter_at: i64,
    metric: Option<&'a Metric>,
    update_previous: bool,
}

fn sample_delta(sample: &Sample, previous: Option<&State>, placed: Placed<'_>) -> Delta {
    let elapsed = previous.map_or(0, |previous| placed.counter_at - previous.sampled_at_ms);
    let changed = |current: i64, before: fn(&Process) -> i64| {
        previous.map_or(0, |previous| {
            delta(current, before(&previous.process), elapsed)
        })
    };
    let cpu = changed(sample.cpu_time_ms, |p| p.cpu_time_ms);
    let read = changed(sample.io_read_bytes, |p| p.io_read_bytes);
    let write = changed(sample.io_write_bytes, |p| p.io_write_bytes);
    // A rebuild for desktop metrics alone keeps the last rates.
    let kept = previous.filter(|_| !placed.update_previous);
    let finite = |value: f64| {
        if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        }
    };
    let rate = |change: i64| {
        if elapsed > 0 {
            finite(change as f64 * 1_000.0 / elapsed as f64)
        } else {
            0.0
        }
    };
    let cpu_percent = kept.map_or_else(
        || {
            if previous.is_some() && elapsed > 0 && elapsed <= MAX_DELTA_INTERVAL_MS {
                cpu as f64 / elapsed as f64 * 100.0
            } else {
                finite(sample.cpu_percent)
            }
        },
        |previous| previous.process.cpu_percent,
    );
    let process = Process {
        identity: Identity {
            pid: sample.pid,
            start_time_ms: sample.start_time_ms,
        },
        ppid: sample.ppid,
        child_pids: placed.child_pids,
        depth: placed.depth,
        name: sample.name.clone(),
        command: command_label(&sample.name, &sample.command),
        status: sample.status.clone(),
        category: placed.category,
        electron_type: placed.metric.map(|metric| metric.kind.clone()),
        electron_service_name: placed
            .metric
            .and_then(|metric| metric.service_name.clone())
            .filter(|name| !name.is_empty()),
        cpu_percent: finite(cpu_percent),
        cpu_time_ms: sample.cpu_time_ms,
        resident_bytes: sample.resident_bytes,
        peak_resident_bytes: sample
            .resident_bytes
            .max(
                placed
                    .metric
                    .map_or(0, |metric| metric.peak_working_set_bytes),
            )
            .max(previous.map_or(0, |previous| previous.process.peak_resident_bytes)),
        virtual_bytes: sample.virtual_bytes,
        io_read_bytes: sample.io_read_bytes,
        io_write_bytes: sample.io_write_bytes,
        io_read_bytes_per_second: kept
            .map_or_else(|| rate(read), |p| p.process.io_read_bytes_per_second),
        io_write_bytes_per_second: kept
            .map_or_else(|| rate(write), |p| p.process.io_write_bytes_per_second),
        io_semantics: sample.io_semantics.clone(),
        idle_wakeups_per_second: placed.metric.map(|metric| metric.idle_wakeups_per_second),
        run_time_ms: sample.run_time_ms,
        first_seen_at: previous.map_or(placed.sampled_at, |p| p.process.first_seen_at),
        last_seen_at: placed.sampled_at,
    };
    Delta {
        cpu_time_ms: cpu,
        io_read_bytes: read,
        io_write_bytes: write,
        process,
    }
}

fn aggregate(processes: &[&Process], counters: GroupCounters) -> Value {
    let sum = |of: fn(&Process) -> i64| processes.iter().map(|p| of(p)).sum::<i64>();
    let total = |of: fn(&Process) -> f64| processes.iter().fold(0.0, |sum, p| sum + of(p));
    json!({
        "processCount": processes.len(),
        "currentCpuPercent": total(|p| p.cpu_percent),
        "cpuTimeMs": counters.cpu_time_ms,
        "currentRssBytes": sum(|p| p.resident_bytes),
        "peakRssBytes": sum(|p| p.peak_resident_bytes),
        "ioReadBytes": counters.io_read_bytes,
        "ioWriteBytes": counters.io_write_bytes,
        "ioReadBytesPerSecond": total(|p| p.io_read_bytes_per_second),
        "ioWriteBytesPerSecond": total(|p| p.io_write_bytes_per_second),
        "processStarts": counters.process_starts,
        "processExits": counters.process_exits,
    })
}

fn count_lifecycle(
    counters: &mut Counters,
    deltas: &[Delta],
    current: &Previous,
    previous: &Previous,
) {
    let mut add = |category: &str, change: &dyn Fn(&mut GroupCounters)| {
        let slot = [0_usize, 1, 2][group(category)];
        change(&mut counters[slot]);
        change(&mut counters[3]);
    };
    for delta in deltas {
        add(delta.process.category, &|counters| {
            counters.cpu_time_ms += delta.cpu_time_ms;
            counters.io_read_bytes += delta.io_read_bytes;
            counters.io_write_bytes += delta.io_write_bytes;
        });
    }
    for (identity, state) in current {
        if !previous.contains_key(identity) {
            add(state.process.category, &|counters| {
                counters.process_starts += 1;
            });
        }
    }
    for (identity, state) in previous {
        if !current.contains_key(identity) {
            add(state.process.category, &|counters| {
                counters.process_exits += 1;
            });
        }
    }
}

pub struct Merge<'a> {
    pub server_pid: u32,
    pub sidecar_pid: Option<u32>,
    pub fallback_sampled_at_ms: i64,
    pub native: Option<&'a Snapshot>,
    pub desktop: Option<&'a Desktop>,
    /// The desktop app's root processes, with the start time where it is known.
    pub electron_roots: &'a HashMap<u32, Option<i64>>,
    pub previous: &'a Previous,
    pub counters: Counters,
    pub update_previous: bool,
    pub accumulate: bool,
}

pub struct Merged {
    pub sampled_at_ms: i64,
    /// In tree order.
    pub deltas: Vec<Delta>,
    pub previous: Previous,
    pub counters: Counters,
}

impl Merged {
    /// The four `ResourceTelemetryAggregate`s.
    pub fn groups(&self) -> Value {
        let of = |slot: usize| -> Vec<&Process> {
            self.deltas
                .iter()
                .map(|delta| &delta.process)
                .filter(|process| group(process.category) == slot)
                .collect()
        };
        let all: Vec<&Process> = self.deltas.iter().map(|delta| &delta.process).collect();
        json!({
            "backend": aggregate(&of(0), self.counters[0]),
            "electron": aggregate(&of(1), self.counters[1]),
            "monitor": aggregate(&of(2), self.counters[2]),
            "allOcean": aggregate(&all, self.counters[3]),
        })
    }
}

/// `mergeProcesses`.
pub fn merge(input: Merge<'_>) -> Merged {
    let native = input.native.map(|native| native.processes.as_slice());
    let metrics = input
        .desktop
        .map_or(&[][..], |desktop| desktop.electron_processes.as_slice());
    let sampled_at_ms = match (input.native, input.desktop) {
        (Some(native), Some(desktop)) => native.sampled_at_unix_ms.max(desktop.sampled_at_unix_ms),
        (Some(native), None) => native.sampled_at_unix_ms,
        (None, Some(desktop)) => desktop.sampled_at_unix_ms,
        (None, None) => input.fallback_sampled_at_ms,
    };
    let native_at = input
        .native
        .map_or(sampled_at_ms, |native| native.sampled_at_unix_ms);
    let desktop_at = input
        .desktop
        .map_or(sampled_at_ms, |desktop| desktop.sampled_at_unix_ms);

    let mut by_pid: HashMap<u32, Sample> = HashMap::new();
    let mut order: Vec<u32> = Vec::new();
    let mut native_pids = HashSet::new();
    for sample in native.into_iter().flatten() {
        native_pids.insert(sample.pid);
        if by_pid.insert(sample.pid, sample.clone()).is_none() {
            order.push(sample.pid);
        }
    }
    let close = |a: i64, b: i64| (a - b).abs() <= ELECTRON_IDENTITY_TOLERANCE_MS;
    let mut metric_of: HashMap<u32, &Metric> = HashMap::new();
    for metric in metrics {
        match by_pid.get(&metric.pid) {
            None => {
                let identity = Identity {
                    pid: metric.pid,
                    start_time_ms: metric.creation_time_ms,
                };
                let sample = synthetic(metric, desktop_at, input.previous.get(&identity));
                by_pid.insert(metric.pid, sample);
                order.push(metric.pid);
                metric_of.insert(metric.pid, metric);
            }
            Some(sample) if close(metric.creation_time_ms, sample.start_time_ms) => {
                metric_of.insert(metric.pid, metric);
            }
            Some(_) => {}
        }
    }

    let mut explicit = HashSet::new();
    let mut wanted: Vec<_> = input.electron_roots.iter().collect();
    wanted.sort_by_key(|(pid, _)| **pid);
    for (pid, expected) in wanted {
        let Some(sample) = by_pid.get(pid) else {
            continue;
        };
        let identity = Identity {
            pid: *pid,
            start_time_ms: sample.start_time_ms,
        };
        let root = match expected {
            Some(expected) => close(sample.start_time_ms, *expected),
            None => {
                metric_of.contains_key(pid)
                    || input
                        .previous
                        .get(&identity)
                        .is_some_and(|state| state.process.category == "electron-main")
            }
        };
        if root {
            explicit.insert(*pid);
        }
    }
    let electron: HashSet<u32> = metric_of.keys().chain(&explicit).copied().collect();
    let mut roots = vec![input.server_pid];
    if !electron.is_empty() {
        let mut inferred: Vec<u32> = electron
            .iter()
            .filter(|pid| !explicit.contains(pid))
            .filter(|pid| {
                by_pid
                    .get(pid)
                    .is_none_or(|sample| !has_electron_ancestor(sample, &by_pid, &electron))
            })
            .copied()
            .collect();
        inferred.sort_unstable();
        let mut named: Vec<u32> = explicit.iter().copied().collect();
        named.sort_unstable();
        for pid in named.into_iter().chain(inferred) {
            if !roots.contains(&pid) {
                roots.push(pid);
            }
        }
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for pid in &order {
        children.entry(by_pid[pid].ppid).or_default().push(*pid);
    }
    for list in children.values_mut() {
        list.sort_unstable();
    }
    let depth_of = depths(&children, &roots);

    let mut previous_next = Previous::new();
    let mut deltas: Vec<Delta> = Vec::new();
    for pid in &order {
        let sample = &by_pid[pid];
        let identity = Identity {
            pid: sample.pid,
            start_time_ms: sample.start_time_ms,
        };
        let counter_at = if metrics.is_empty() || native_pids.contains(pid) {
            native_at
        } else {
            desktop_at
        };
        let metric = metric_of
            .get(pid)
            .copied()
            .filter(|metric| close(metric.creation_time_ms, sample.start_time_ms));
        let category = if *pid == input.server_pid {
            "server"
        } else if input.sidecar_pid == Some(*pid) {
            "resource-monitor"
        } else if explicit.contains(pid) {
            "electron-main"
        } else if let Some(metric) = metric {
            electron_category(&metric.kind)
        } else if under(*pid, &by_pid, &electron, input.server_pid) {
            inferred_electron_category(sample)
        } else {
            "server-child"
        };
        let found = sample_delta(
            sample,
            input.previous.get(&identity),
            Placed {
                category,
                child_pids: children.get(pid).cloned().unwrap_or_default(),
                depth: depth_of.get(pid).copied().unwrap_or(0),
                sampled_at: sampled_at_ms,
                counter_at,
                metric,
                update_previous: input.update_previous,
            },
        );
        previous_next.insert(
            identity,
            State {
                process: found.process.clone(),
                sampled_at_ms: counter_at,
            },
        );
        deltas.push(found);
    }
    let deltas = in_tree_order(deltas, &children, &roots);
    let mut counters = input.counters;
    if input.update_previous && input.accumulate {
        count_lifecycle(&mut counters, &deltas, &previous_next, input.previous);
    }
    Merged {
        sampled_at_ms,
        deltas,
        previous: if input.update_previous {
            previous_next
        } else {
            input.previous.clone()
        },
        counters,
    }
}

/// Each root with its descendants under it, then anything no root reaches.
fn in_tree_order(
    deltas: Vec<Delta>,
    children: &HashMap<u32, Vec<u32>>,
    roots: &[u32],
) -> Vec<Delta> {
    let by_pid: HashMap<u32, usize> = deltas
        .iter()
        .enumerate()
        .map(|(index, delta)| (delta.process.identity.pid, index))
        .collect();
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    let visit = |start: u32, visited: &mut HashSet<u32>, order: &mut Vec<usize>| {
        let mut stack = vec![start];
        while let Some(pid) = stack.pop() {
            let Some(index) = by_pid.get(&pid) else {
                continue;
            };
            if !visited.insert(pid) {
                continue;
            }
            order.push(*index);
            stack.extend(children.get(&pid).into_iter().flatten().rev());
        }
    };
    for root in roots {
        visit(*root, &mut visited, &mut order);
    }
    if order.len() < deltas.len() {
        let mut rest: Vec<(u32, u32)> = deltas
            .iter()
            .map(|delta| (delta.process.depth, delta.process.identity.pid))
            .collect();
        rest.sort_unstable();
        for (_, pid) in rest {
            visit(pid, &mut visited, &mut order);
        }
    }
    let mut taken: Vec<Option<Delta>> = deltas.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|index| taken[index].take())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(pid: u32, ppid: u32, cpu_time_ms: i64) -> Sample {
        Sample {
            pid,
            ppid,
            start_time_ms: 1_000,
            run_time_ms: 0,
            name: "node.exe".into(),
            command: "node.exe claude".into(),
            electron_role: None,
            status: "Run".into(),
            cpu_percent: 1.0,
            cpu_time_ms,
            resident_bytes: 10,
            virtual_bytes: 20,
            io_read_bytes: 0,
            io_write_bytes: 0,
            io_semantics: "all-io".into(),
        }
    }

    #[test]
    fn orders_the_tree_and_rates_the_processor_from_two_samples() {
        let snapshot = |at: i64, cpu: i64| Snapshot {
            sequence: at,
            sampled_at_unix_ms: at,
            collection_duration_micros: 0,
            scanned_process_count: 3,
            retained_process_count: 3,
            inaccessible_process_count: 0,
            request_id: None,
            external_processes: None,
            processes: vec![sample(30, 20, cpu), sample(10, 1, 0), sample(20, 10, 0)],
        };
        let roots = HashMap::new();
        let run = |snapshot: &Snapshot, previous: &Previous, counters| {
            merge(Merge {
                server_pid: 10,
                sidecar_pid: None,
                fallback_sampled_at_ms: 0,
                native: Some(snapshot),
                desktop: None,
                electron_roots: &roots,
                previous,
                counters,
                update_previous: true,
                accumulate: true,
            })
        };
        let first = run(&snapshot(1_000, 100), &Previous::new(), Counters::default());
        let next = run(&snapshot(2_000, 600), &first.previous, first.counters);
        let seen: Vec<_> = next
            .deltas
            .iter()
            .map(|delta| {
                let process = &delta.process;
                (process.identity.pid, process.depth, process.category)
            })
            .collect();
        assert_eq!(
            seen,
            [
                (10, 0, "server"),
                (20, 1, "server-child"),
                (30, 2, "server-child")
            ]
        );
        assert_eq!(next.deltas[2].process.cpu_percent, 50.0);
        assert_eq!(next.deltas[2].process.command, "claude");
        assert_eq!(next.groups()["allOcean"]["processStarts"], 3);
    }
}
