use crate::Fallible;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

pub const CLOCK_TICKS_PER_SECOND: u64 = 100;
pub const PEAK_SAMPLE_INTERVAL_MS: u64 = 5;

fn stat_fields(pid: &str) -> Fallible<Vec<String>> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|error| format!("read /proc/{pid}/stat: {error}"))?;
    let after = text.rfind(')').ok_or_else(|| format!("/proc/{pid}/stat has no command"))?;
    Ok(text[after + 1..].split_whitespace().map(str::to_string).collect())
}

fn field(fields: &[String], index: usize) -> Fallible<u64> {
    fields
        .get(index)
        .and_then(|text| text.parse::<u64>().ok())
        .ok_or_else(|| format!("stat field {index}"))
}

pub fn cpu_ms(pid: &str) -> Fallible<u64> {
    let fields = stat_fields(pid)?;
    let ticks = field(&fields, 11)? + field(&fields, 12)? + field(&fields, 13)? + field(&fields, 14)?;
    Ok(ticks * 1000 / CLOCK_TICKS_PER_SECOND)
}

fn parent_of(pid: &str) -> Option<u64> {
    stat_fields(pid).ok().and_then(|fields| field(&fields, 1).ok())
}

pub fn status_kb(pid: &str, name: &str) -> u64 {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return 0;
    };
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn rss_kb(pid: &str) -> u64 {
    status_kb(pid, "VmRSS")
}

pub fn peak_rss_kb(pid: &str) -> u64 {
    status_kb(pid, "VmHWM")
}

fn descendants(root: u64) -> Vec<u64> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut parents: BTreeMap<u64, u64> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|text| text.parse::<u64>().ok()) else {
            continue;
        };
        if let Some(parent) = parent_of(&pid.to_string()) {
            parents.insert(pid, parent);
        }
    }
    let mut found = Vec::new();
    for &pid in parents.keys() {
        let mut at = pid;
        let mut hops = 0;
        while at != root && at > 1 && hops < 64 {
            at = parents.get(&at).copied().unwrap_or(0);
            hops += 1;
        }
        if at == root && pid != root {
            found.push(pid);
        }
    }
    found
}

pub fn has_descendants(root: u64) -> bool {
    !descendants(root).is_empty()
}

fn descendants_peak_kb(root: u64) -> u64 {
    descendants(root)
        .into_iter()
        .map(|pid| peak_rss_kb(&pid.to_string()))
        .max()
        .unwrap_or(0)
}

pub struct PeakSampler {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl PeakSampler {
    pub fn start(root: u32) -> PeakSampler {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let handle = {
            let stop = Arc::clone(&stop);
            let peak = Arc::clone(&peak);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    peak.fetch_max(descendants_peak_kb(u64::from(root)), Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(PEAK_SAMPLE_INTERVAL_MS));
                }
            })
        };
        PeakSampler {
            stop,
            peak,
            handle: Some(handle),
        }
    }

    pub fn finish(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.join().expect("peak sampler");
        }
        self.peak.load(Ordering::Relaxed)
    }
}

pub fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    assert!((0.0..=1.0).contains(&fraction));
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    sorted[index]
}

pub fn sorted(mut values: Vec<f64>) -> Vec<f64> {
    values.sort_by(f64::total_cmp);
    values
}

pub fn machine() -> String {
    let cores = std::thread::available_parallelism().map_or(0, |count| count.get());
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let model = cpuinfo
        .lines()
        .find_map(|line| {
            line.strip_prefix("model name")?
                .split_once(':')
                .map(|(_, model)| model.trim().to_string())
        })
        .unwrap_or_else(|| "unknown cpu".to_string());
    let memory_kb = status_line("/proc/meminfo", "MemTotal");
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    format!(
        "{cores} cores (nproc), {model}, {} GiB RAM, Linux {}",
        memory_kb / (1024 * 1024),
        kernel.trim()
    )
}

fn status_line(file: &str, name: &str) -> u64 {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0)
}

pub fn ms(value: f64) -> String {
    if value >= 10_000.0 {
        format!("{:.1} s", value / 1000.0)
    } else if value >= 100.0 {
        format!("{value:.0} ms")
    } else if value >= 1.0 {
        format!("{value:.1} ms")
    } else {
        format!("{:.0} µs", value * 1000.0)
    }
}

pub fn bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut scaled = value as f64;
    let mut unit = 0;
    while scaled >= 1024.0 && unit + 1 < UNITS.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value} B")
    } else {
        format!("{scaled:.1} {}", UNITS[unit])
    }
}

pub fn count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub fn ratio(numerator: f64, denominator: f64) -> String {
    if denominator <= 0.0 {
        return "n/a".to_string();
    }
    let value = numerator / denominator;
    if value >= 10.0 {
        format!("{value:.0}x")
    } else {
        format!("{value:.1}x")
    }
}
