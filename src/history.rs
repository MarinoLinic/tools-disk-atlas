//! Readers for Disk Atlas's original append-only history format.
use crate::{key, workspace::read_optional};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(any(windows, test))]
use std::{
    fs::{self, OpenOptions},
    io::{Seek, SeekFrom, Write},
};

const MAX_MONTH_BYTES: u64 = 256 * 1024 * 1024;
const MAX_LINE: u64 = 1024 * 1024;
const MAX_MONTH_LINES: usize = 250_000;
const MAX_GROUPS: usize = 4096;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "PascalCase")]
pub struct Sample {
    pub at_utc: DateTime<Utc>,
    pub free: u64,
    pub total: u64,
    pub available_memory: u64,
    pub pagefile: Option<u64>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub uptime_ms: Option<u64>,
    #[serde(default)]
    pub awake_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "PascalCase")]
pub struct Observation {
    pub at_utc: DateTime<Utc>,
    pub started_utc: DateTime<Utc>,
    pub plan: String,
    pub path: String,
    pub allocated: u64,
    pub logical: u64,
    pub files: u64,
    pub errors: u64,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub largest: Vec<FileExample>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "PascalCase")]
pub struct FileExample {
    pub path: String,
    pub allocated: u64,
    pub logical: u64,
    #[serde(default = "known")]
    pub allocation_known: bool,
}

fn known() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct CollectorStatus {
    pub pid: u32,
    pub at_utc: DateTime<Utc>,
    pub state: String,
    pub scanning: Option<String>,
    pub dirty: usize,
    pub scopes: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Scope {
    pub path: String,
    #[serde(default)]
    pub excluded: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Config {
    pub enabled: bool,
    pub sample_seconds: u64,
    pub folder_minutes: u64,
    pub sweep_hours: u64,
    pub scopes: Vec<Scope>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plan: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct History {
    pub points: Vec<Sample>,
    pub gaps: Vec<Gap>,
    pub folder_changes: Vec<FolderChange>,
    pub sample_count: usize,
    pub folder_measurements: usize,
    pub incomplete_lines: usize,
    pub limited: bool,
    pub collector: Option<CollectorStatus>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Gap {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub label: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct FolderChange {
    pub path: String,
    pub delta_bytes: i64,
    pub before: Observation,
    pub after: Observation,
    pub starts_late: bool,
}

pub(crate) struct FolderComparison {
    pub changes: Vec<FolderChange>,
    pub measurements: usize,
    pub incomplete_lines: usize,
    pub limited: bool,
}

#[derive(Default)]
struct Endpoints {
    prior: Option<Observation>,
    first: Option<Observation>,
    last: Option<Observation>,
}

#[derive(Default)]
struct ReaderStatus {
    incomplete_lines: usize,
    limited: bool,
}

pub fn read(
    directory: &Path,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    cancel: &AtomicBool,
) -> Result<History> {
    let span = to - from;
    validate_range(from, to)?;
    let mut report = History {
        // Status is optional and may be changing while the separate collector is running.
        collector: read_optional(&directory.join("status.json")).ok().flatten(),
        ..Default::default()
    };
    let mut stats = ReaderStatus::default();
    let mut samples = Vec::<Sample>::new();
    stream(
        directory,
        "samples",
        from,
        to,
        cancel,
        &mut stats,
        |sample: Sample| {
            if (from..=to).contains(&sample.at_utc) {
                samples.push(sample);
            }
        },
    )?;
    samples.sort_by_key(|point| point.at_utc);
    samples.dedup_by_key(|point| point.at_utc);
    report.sample_count = samples.len();
    for pair in samples.windows(2) {
        if is_gap(&pair[0], &pair[1]) {
            if report.gaps.len() == 20_000 {
                stats.limited = true;
                break;
            }
            report.gaps.push(Gap {
                start: pair[0].at_utc,
                end: pair[1].at_utc,
                label: gap_label(&pair[0], &pair[1]),
            });
        }
    }
    report.points = reduce(samples, span);
    let comparison = compare_folders(directory, from, to, cancel)?;
    report.folder_changes = comparison.changes;
    report.folder_measurements = comparison.measurements;
    report.incomplete_lines = stats.incomplete_lines + comparison.incomplete_lines;
    report.limited = stats.limited || comparison.limited;
    Ok(report)
}

fn validate_range(from: DateTime<Utc>, to: DateTime<Utc>) -> Result<()> {
    let span = to - from;
    ensure!(
        span > Duration::zero() && span <= Duration::days(367),
        "Choose a history range up to one year"
    );
    Ok(())
}

pub(crate) fn compare_folders(
    directory: &Path,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    cancel: &AtomicBool,
) -> Result<FolderComparison> {
    validate_range(from, to)?;
    let mut measurements = 0;
    let mut stats = ReaderStatus::default();
    let first = from - Duration::hours(12);
    let mut newest = None::<(DateTime<Utc>, String)>;
    let mut groups = HashMap::<(String, String), Endpoints>::new();
    let mut group_limited = false;
    stream(
        directory,
        "folders",
        first,
        to,
        cancel,
        &mut stats,
        |arrival: Observation| {
            if arrival.at_utc < first || arrival.at_utc > to {
                return;
            }
            if arrival.at_utc >= from {
                measurements += 1;
            }
            if newest.as_ref().is_none_or(|(at, _)| arrival.at_utc >= *at) {
                newest = Some((arrival.at_utc, arrival.plan.clone()));
            }
            let group = (arrival.plan.clone(), key(&arrival.path));
            if groups.len() >= MAX_GROUPS && !groups.contains_key(&group) {
                group_limited = true;
                return;
            }
            let set = groups.entry(group).or_default();
            if arrival.at_utc <= from {
                if set
                    .prior
                    .as_ref()
                    .is_none_or(|old| arrival.at_utc >= old.at_utc)
                {
                    set.prior = Some(arrival.clone());
                }
            } else if set
                .first
                .as_ref()
                .is_none_or(|old| arrival.at_utc < old.at_utc)
            {
                set.first = Some(arrival.clone());
            }
            if set
                .last
                .as_ref()
                .is_none_or(|old| arrival.at_utc >= old.at_utc)
            {
                set.last = Some(arrival);
            }
        },
    )?;
    let mut changes = Vec::new();
    if let Some((_, plan)) = newest {
        changes = groups
            .into_iter()
            .filter_map(|((stamp, _), set)| {
                if stamp != plan {
                    return None;
                }
                let before = set.prior.or(set.first)?;
                let after = set.last?;
                if after.at_utc <= from
                    || after.at_utc <= before.at_utc
                    || [&before, &after]
                        .into_iter()
                        .any(|entry| entry.errors > 0 && entry.files == 0)
                {
                    return None;
                }
                let delta =
                    i64::try_from(i128::from(after.allocated) - i128::from(before.allocated))
                        .unwrap_or(if after.allocated > before.allocated {
                            i64::MAX
                        } else {
                            i64::MIN
                        });
                Some(FolderChange {
                    path: after.path.clone(),
                    delta_bytes: delta,
                    starts_late: before.at_utc > from,
                    before,
                    after,
                })
            })
            .collect();
        changes.sort_by(|a, b| {
            b.delta_bytes
                .unsigned_abs()
                .cmp(&a.delta_bytes.unsigned_abs())
                .then_with(|| a.path.cmp(&b.path))
        });
    }
    Ok(FolderComparison {
        changes,
        measurements,
        incomplete_lines: stats.incomplete_lines,
        limited: stats.limited || group_limited,
    })
}

fn stream<T: DeserializeOwned>(
    directory: &Path,
    prefix: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    cancel: &AtomicBool,
    stats: &mut ReaderStatus,
    mut visit: impl FnMut(T),
) -> Result<()> {
    let mut month = Utc
        .with_ymd_and_hms(from.year(), from.month(), 1, 0, 0, 0)
        .single()
        .context("Choose a valid history month")?;
    let mut line = Vec::with_capacity(4096);
    while month <= to {
        ensure!(
            !cancel.load(Ordering::Relaxed),
            "History request was superseded"
        );
        let path = month_path(directory, prefix, month);
        month = month
            .checked_add_months(chrono::Months::new(1))
            .context("History date overflow")?;
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("Open {}", path.display())),
        };
        if file.metadata()?.len() > MAX_MONTH_BYTES {
            stats.limited = true;
            continue;
        }
        let mut reader = BufReader::new(file);
        for count in 0..=MAX_MONTH_LINES {
            ensure!(
                !cancel.load(Ordering::Relaxed),
                "History request was superseded"
            );
            line.clear();
            if reader
                .by_ref()
                .take(MAX_LINE + 1)
                .read_until(b'\n', &mut line)?
                == 0
            {
                break;
            }
            if count == MAX_MONTH_LINES {
                stats.limited = true;
                break;
            }
            if line.len() as u64 > MAX_LINE {
                if !line.ends_with(b"\n") {
                    reader.skip_until(b'\n')?;
                }
                stats.incomplete_lines += 1;
                continue;
            }
            let data = line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&line);
            match serde_json::from_slice(data) {
                Ok(value) => visit(value),
                Err(_) => stats.incomplete_lines += 1,
            }
        }
    }
    Ok(())
}

fn month_path(directory: &Path, prefix: &str, at: DateTime<Utc>) -> PathBuf {
    directory.join(format!("{prefix}-{}.jsonl", at.format("%Y-%m")))
}

fn is_gap(before: &Sample, after: &Sample) -> bool {
    after.at_utc - before.at_utc > Duration::minutes(3) || after.note.starts_with("Sampling gap")
}

fn gap_label(before: &Sample, after: &Sample) -> &'static str {
    if let (Some(first), Some(last)) = (before.uptime_ms, after.uptime_ms) {
        if last < first {
            return "Windows restarted";
        }
        if let (Some(a), Some(b)) = (before.awake_ms, after.awake_ms) {
            let elapsed = last - first;
            if b >= a
                && elapsed.saturating_sub(b - a) >= 120_000
                && (after.at_utc - before.at_utc)
                    .num_milliseconds()
                    .abs_diff(elapsed as i64)
                    < 90_000
            {
                return "Sleep detected";
            }
        }
    }
    "No samples"
}

fn reduce(samples: Vec<Sample>, span: Duration) -> Vec<Sample> {
    let seconds = if span > Duration::days(100) {
        10_800
    } else if span > Duration::days(32) {
        3_600
    } else {
        return samples;
    };
    let mut selected = Vec::new();
    let mut start = 0;
    for end in 1..=samples.len() {
        if end < samples.len()
            && samples[end].at_utc.timestamp().div_euclid(seconds)
                == samples[start].at_utc.timestamp().div_euclid(seconds)
            && !is_gap(&samples[end - 1], &samples[end])
        {
            continue;
        }
        let bucket = &samples[start..end];
        let points = bucket.iter().enumerate();
        let max_stacked = points
            .clone()
            .max_by_key(|(_, p)| p.free.saturating_add(p.pagefile.unwrap_or(0)));
        let min_page = points
            .clone()
            .filter(|(_, p)| p.pagefile.is_some())
            .min_by_key(|(_, p)| p.pagefile);
        let max_page = points
            .clone()
            .filter(|(_, p)| p.pagefile.is_some())
            .max_by_key(|(_, p)| p.pagefile);
        let mut ids: Vec<_> = [
            Some(0),
            Some(bucket.len() - 1),
            points.clone().min_by_key(|(_, p)| p.free).map(|(i, _)| i),
            points.clone().max_by_key(|(_, p)| p.free).map(|(i, _)| i),
            points
                .clone()
                .find(|(_, p)| p.pagefile.is_none())
                .map(|(i, _)| i),
            min_page.map(|(i, _)| i),
            max_page.map(|(i, _)| i),
            max_stacked.map(|(i, _)| i),
        ]
        .into_iter()
        .flatten()
        .collect();
        ids.sort_unstable();
        ids.dedup();
        selected.extend(ids.into_iter().map(|i| bucket[i].clone()));
        start = end;
    }
    selected
}

// The seed writer holds the collector lock. Reconcile exact rows, including a write
// that reached disk immediately before an interrupted import.
#[cfg(windows)]
pub(crate) fn import_rows<T: Serialize + DeserializeOwned + Eq + std::hash::Hash>(
    directory: &Path,
    kind: &str,
    rows: &[T],
    at: impl Fn(&T) -> DateTime<Utc>,
) -> Result<()> {
    let month = |row: &T| (at(row).year(), at(row).month());
    for batch in rows.chunk_by(|a, b| month(a) == month(b)) {
        let date = at(&batch[0]);
        let missing = || -> Result<_> {
            let mut remaining: std::collections::HashSet<_> = batch.iter().collect();
            let mut stats = ReaderStatus::default();
            // stream visits the entire month without display filtering or downsampling.
            stream(
                directory,
                kind,
                date,
                date,
                &AtomicBool::new(false),
                &mut stats,
                |row: T| {
                    remaining.remove(&row);
                },
            )?;
            ensure!(
                !stats.limited,
                "History month exceeds import verification limits"
            );
            Ok(remaining)
        };
        let remaining = missing()?;
        if !remaining.is_empty() {
            for row in batch.iter().filter(|row| remaining.contains(*row)) {
                append(directory, kind, at(row), row)?;
            }
            ensure!(
                missing()?.is_empty(),
                "Incomplete history import for {kind}"
            );
        }
    }
    Ok(())
}

// The caller must own the history writer lock. Preserve torn tails as separate lines.
#[cfg(any(windows, test))]
pub(crate) fn append<T: Serialize>(
    directory: &Path,
    kind: &str,
    at: DateTime<Utc>,
    value: &T,
) -> Result<()> {
    fs::create_dir_all(directory)?;
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(month_path(directory, kind, at))?;
    let terminator = if file.metadata()?.len() != 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        last != *b"\n"
    } else {
        false
    };
    let mut line = if terminator { vec![b'\n'] } else { Vec::new() };
    serde_json::to_writer(&mut line, value)?;
    line.push(b'\n');
    file.write_all(&line)?;
    file.sync_data()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_history_preserves_month_boundary_torn_tail_and_partition() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let from: DateTime<Utc> = "2026-11-30T23:59:00Z".parse()?;
        let to = from + Duration::minutes(8);
        let sample = |delta, free, uptime| {
            json!({
                "AtUtc":from + Duration::minutes(delta),"Free":free,"Total":900,
                "AvailableMemory":27,"Pagefile":null,"UptimeMs":uptime
            })
        };
        for (min, free, uptime) in [(0, 300, 900_000), (1, 320, 960_000), (6, 220, 10_000)] {
            let at = from + Duration::minutes(min);
            append(dir.path(), "samples", at, &sample(min, free, uptime))?;
        }
        let dec = month_path(dir.path(), "samples", to);
        OpenOptions::new()
            .append(true)
            .open(&dec)?
            .write_all(b"{\"torn\":")?;
        append(dir.path(), "samples", to, &sample(8, 240, 120_000))?;
        let original = fs::read(&dec)?;
        for (min, size, plan, name, errors) in [
            (-10, 50, "A", r"S:\Old", 0),
            (1, 10, "A", r"S:\Old", 0),
            (-2, 120, "B", r"S:\Archive", 0),
            (6, 150, "B", r"s:\archive", 0),
            (8, 92, "B", r"s:\archive", 0),
            (0, 50, "B", r"S:\Unreadable", 0),
            (5, 0, "B", r"S:\Unreadable", 1),
        ] {
            let at = from + Duration::minutes(min);
            append(
                dir.path(),
                "folders",
                at,
                &json!({
                    "AtUtc":at,"StartedUtc":at,"Path":name,"Plan":plan,"Allocated":size,
                    "Logical":size,"Files":if errors == 0 {1} else {0},"Errors":errors
                }),
            )?;
        }
        let view = read(dir.path(), from, to, &AtomicBool::new(false))?;
        assert_eq!(view.sample_count, 4);
        assert_eq!(view.gaps[0].label, "Windows restarted");
        assert_eq!(view.incomplete_lines, 1);
        assert_eq!(view.folder_changes.len(), 1);
        assert_eq!(view.folder_changes[0].delta_bytes, -28);
        let selection = compare_folders(
            dir.path(),
            from + Duration::minutes(2),
            from + Duration::minutes(7),
            &AtomicBool::new(false),
        )?;
        assert_eq!(selection.changes.len(), 1);
        assert_eq!(selection.changes[0].delta_bytes, 30);
        assert_eq!(selection.incomplete_lines, 0);
        assert_eq!(fs::read(&dec)?, original);
        Ok(())
    }
}
