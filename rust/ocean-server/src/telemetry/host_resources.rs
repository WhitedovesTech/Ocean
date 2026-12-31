//! Host CPU, memory, and disk snapshot for `server.getHostResources`.

use std::{
    path::Path,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

const CACHE_TTL: Duration = Duration::from_secs(5);
const CPU_MAX_AGE: Duration = Duration::from_secs(30);
const CPU_SAMPLE_DELAY: Duration = Duration::from_millis(200);
const MAX_REPORTED_DISKS: usize = 16;

#[derive(Clone, Copy)]
struct CpuReading {
    idle: u64,
    total: u64,
    at: Instant,
}

#[derive(Default)]
struct Cache {
    last_cpu: Option<CpuReading>,
    snapshot: Option<(Instant, Value)>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

#[cfg(windows)]
fn read_cpu() -> Option<CpuReading> {
    let times = ocean_windows::system_times()?;
    Some(CpuReading {
        idle: times.idle,
        total: times.total,
        at: Instant::now(),
    })
}

#[cfg(not(windows))]
fn read_cpu() -> Option<CpuReading> {
    None
}

fn cpu_utilization(before: CpuReading, after: CpuReading) -> Option<f64> {
    if after.at.duration_since(before.at) > CPU_MAX_AGE
        || after.total <= before.total
        || after.idle < before.idle
    {
        return None;
    }
    let total_delta = (after.total - before.total) as f64;
    let idle_delta = (after.idle - before.idle) as f64;
    Some((1.0 - idle_delta / total_delta).clamp(0.0, 1.0))
}

#[cfg(windows)]
fn drive_letter(path: &Path) -> Option<char> {
    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

#[cfg(windows)]
fn read_disks(ocean_dirs: &[&Path]) -> (Option<u64>, Option<u64>, Vec<Value>) {
    let ocean_letters: Vec<char> = ocean_dirs.iter().filter_map(|p| drive_letter(p)).collect();
    let mut entries: Vec<(bool, u64, String, Value)> = ocean_windows::fixed_drives()
        .into_iter()
        .map(|disk| {
            let is_ocean = drive_letter(Path::new(&disk.mount))
                .is_some_and(|letter| ocean_letters.contains(&letter));
            let mut value = json!({
                "mount": disk.mount,
                "freeBytes": disk.free_bytes,
                "totalBytes": disk.total_bytes,
            });
            if let Some(label) = disk.label {
                value["label"] = json!(label);
            }
            if is_ocean {
                value["isOceanStorage"] = json!(true);
            }
            (is_ocean, disk.total_bytes, disk.mount, value)
        })
        .collect();
    entries.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    entries.truncate(MAX_REPORTED_DISKS);
    let primary = entries
        .iter()
        .filter(|entry| entry.0)
        .min_by_key(|entry| entry.3["freeBytes"].as_u64().unwrap_or(u64::MAX))
        .or_else(|| entries.first());
    let disk_free = primary.and_then(|entry| entry.3["freeBytes"].as_u64());
    let disk_total = primary.and_then(|entry| entry.3["totalBytes"].as_u64());
    let disks = entries.into_iter().map(|entry| entry.3).collect();
    (disk_free, disk_total, disks)
}

#[cfg(not(windows))]
fn read_disks(_ocean_dirs: &[&Path]) -> (Option<u64>, Option<u64>, Vec<Value>) {
    (None, None, Vec::new())
}

#[cfg(windows)]
fn read_memory() -> (u64, u64) {
    match ocean_windows::memory_status() {
        Some(memory) => (
            memory.available_bytes.min(memory.total_bytes),
            memory.total_bytes,
        ),
        None => (0, 0),
    }
}

#[cfg(not(windows))]
fn read_memory() -> (u64, u64) {
    (0, 0)
}

pub(crate) async fn read(state_dir: Option<&Path>) -> Value {
    let now = Instant::now();
    let last_cpu = {
        let cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, value)) = &cache.snapshot
            && now.duration_since(*at) < CACHE_TTL
        {
            return value.clone();
        }
        cache.last_cpu
    };
    let mut cpu = read_cpu();
    let mut previous = last_cpu.or(cpu);
    let need_delay = match (previous, cpu) {
        (Some(before), Some(after)) => cpu_utilization(before, after).is_none(),
        _ => false,
    };
    if need_delay {
        previous = cpu;
        tokio::time::sleep(CPU_SAMPLE_DELAY).await;
        cpu = read_cpu();
    }
    let utilization = match (previous, cpu) {
        (Some(before), Some(after)) => cpu_utilization(before, after),
        _ => None,
    };
    let cpu_count = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let (available_memory, total_memory) = read_memory();
    let base_dir = state_dir.and_then(Path::parent).or(state_dir);
    let worktrees_dir = base_dir.map(|dir| dir.join("worktrees"));
    let mut ocean_dirs = Vec::new();
    if let Some(dir) = base_dir {
        ocean_dirs.push(dir);
    }
    if let Some(dir) = worktrees_dir.as_deref() {
        ocean_dirs.push(dir);
    }
    let (disk_free, disk_total, disks) = read_disks(&ocean_dirs);
    let mut snapshot = json!({
        "sampledAt": super::now_ms(),
        "cpuUtilization": utilization,
        "cpuCount": cpu_count,
        "availableMemoryBytes": available_memory,
        "totalMemoryBytes": total_memory,
        "diskFreeBytes": disk_free,
        "diskTotalBytes": disk_total,
    });
    if !disks.is_empty() {
        snapshot["disks"] = Value::Array(disks);
    }
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(reading) = cpu {
        cache.last_cpu = Some(reading);
    }
    cache.snapshot = Some((Instant::now(), snapshot.clone()));
    snapshot
}
