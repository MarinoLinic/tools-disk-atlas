//! Background history collection without the former Windows runtime.
use crate::{
    history::{self, CollectorStatus, Config, FileExample, Observation, Sample, Scope},
    key, scan_allocation, skip,
    workspace::{Workspace, inside, read_optional, write_json},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::{self, ReadDir},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        GetDiskFreeSpaceExW, GetDiskFreeSpaceW, OPEN_EXISTING, ReadDirectoryChangesW,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
            REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
            RegSetValueExW,
        },
        SystemInformation::{GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, CreateEventW, CreateMutexW, EVENT_MODIFY_STATE,
            GetCurrentProcess, OpenEventW, OpenMutexW, ReleaseMutex, ResetEvent, SetEvent,
            SetPriorityClass, WaitForSingleObject,
        },
        WindowsProgramming::QueryUnbiasedInterruptTime,
    },
};

const SCOPE_LIMIT: usize = 96;
const FILE_LIMIT: usize = 8;
const PROBE_SLICE: Duration = Duration::from_millis(25);
const WAIT_MS: u32 = 1_000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "Disk Atlas Collector";

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct Handle(HANDLE);

impl Handle {
    fn valid(handle: HANDLE) -> Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error()).context("Open a Windows handle");
        }
        Ok(Self(handle))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub(crate) struct Claim(Handle);

impl Drop for Claim {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0.0) };
    }
}

pub(crate) fn claim_reporting(workspace: &Workspace) -> Result<Option<Claim>> {
    let name = if workspace.installed_executable().is_ok() {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        format!(r"Local\DiskAtlas-{user}")
    } else {
        format!(r"Local\DiskAtlas-Rust-{}", identity(workspace.directory())?)
    };
    let name = wide(name);
    let mutex = unsafe { CreateMutexW(null(), 1, name.as_ptr()) };
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let mutex = Handle::valid(mutex)?;
    Ok(if existed { None } else { Some(Claim(mutex)) })
}

fn identity(path: &Path) -> Result<String> {
    let full = std::path::absolute(path)?;
    Ok(digest(&full.to_string_lossy().to_uppercase(), 20))
}

fn digest(value: &str, characters: usize) -> String {
    format!("{:X}", Sha256::digest(value.as_bytes()))[..characters].to_owned()
}

fn events(directory: &Path) -> Result<(Vec<u16>, Vec<u16>)> {
    let id = identity(directory)?;
    Ok((
        wide(format!(r"Local\DiskAtlasCollector-{id}")),
        wide(format!(r"Local\DiskAtlasCollectorStop-{id}")),
    ))
}

pub fn running(directory: &Path) -> bool {
    let Ok((mutex, _)) = events(directory) else {
        return false;
    };
    Handle::valid(unsafe { OpenMutexW(SYNCHRONIZE, 0, mutex.as_ptr()) }).is_ok()
}

pub fn stop(directory: &Path) -> Result<()> {
    let (_, stop) = events(directory)?;
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, stop.as_ptr()) };
    if event.is_null() && unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    let event = Handle::valid(event).context("Find the collector stop signal")?;
    ensure!(
        unsafe { SetEvent(event.0) } != 0,
        "Signal the collector to stop"
    );
    Ok(())
}

pub fn config(directory: &Path) -> Result<Option<Config>> {
    read_optional(&directory.join("config.json"))
}

fn validate(config: &mut Config) -> Result<()> {
    ensure!(
        (1..=3600).contains(&config.sample_seconds)
            && (1..=1440).contains(&config.folder_minutes)
            && (1..=168).contains(&config.sweep_hours)
            && (1..=SCOPE_LIMIT).contains(&config.scopes.len()),
        "Invalid history sampling limits"
    );
    let root = &config.scopes[0].path;
    let root_volume = volume(Path::new(root))?;
    let mut unique = HashSet::new();
    let scopes: Vec<_> = config.scopes.iter().map(|scope| key(&scope.path)).collect();
    let contained = |child: &str, parent: &str| {
        child == parent
            || child
                .strip_prefix(parent.trim_end_matches('\\'))
                .is_some_and(|tail| tail.starts_with('\\'))
    };
    for (i, scope) in config.scopes.iter().enumerate() {
        let path = Path::new(&scope.path);
        ensure!(
            path.is_absolute()
                && !scope.path.starts_with(r"\\")
                && !scope.path.contains('\0')
                && !path
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir)),
            "Choose an absolute path on a local volume"
        );
        ensure!(
            volume(path)? == root_volume && contained(&scopes[i], &scopes[0]),
            "Monitor paths under one local root"
        );
        ensure!(
            unique.insert(scopes[i].as_str()),
            "Duplicate monitored folder"
        );
    }
    for i in 0..config.scopes.len() {
        config.scopes[i].excluded = (0..scopes.len())
            .filter(|&j| {
                j != i
                    && contained(&scopes[j], &scopes[i])
                    && !(0..scopes.len()).any(|m| {
                        m != i
                            && m != j
                            && contained(&scopes[j], &scopes[m])
                            && contained(&scopes[m], &scopes[i])
                    })
            })
            .map(|j| config.scopes[j].path.clone())
            .collect();
    }
    // The original implementation computed its plan from normalized scope path order.
    // Retaining that identity lets old and new observations compare without merging partitions.
    config.plan = digest(
        &config
            .scopes
            .iter()
            .map(|scope| scope.path.to_uppercase())
            .collect::<Vec<_>>()
            .join("\n"),
        16,
    );
    Ok(())
}

fn volume(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "Choose an absolute path on a local volume"
    );
    path.ancestors()
        .last()
        .map(Path::to_path_buf)
        .context("Find the local volume")
}

pub(crate) fn cluster(path: &Path) -> u64 {
    let Ok(root) = volume(path) else {
        return 4096;
    };
    let root = wide(&root);
    let (mut sectors, mut bytes) = (0, 0);
    if unsafe {
        GetDiskFreeSpaceW(
            root.as_ptr(),
            &mut sectors,
            &mut bytes,
            null_mut(),
            null_mut(),
        )
    } == 0
    {
        4096
    } else {
        u64::from(sectors).saturating_mul(u64::from(bytes)).max(1)
    }
}

pub fn sample(path: &Path) -> Result<Sample> {
    let root = volume(path)?;
    let root_path = wide(&root);
    let (mut free, mut total) = (0, 0);
    if unsafe { GetDiskFreeSpaceExW(root_path.as_ptr(), &mut free, &mut total, null_mut()) } == 0 {
        return Err(io::Error::last_os_error()).context("Read volume free space");
    }
    let mut memory = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut memory) } == 0 {
        return Err(io::Error::last_os_error()).context("Read physical memory availability");
    }
    let pagefile = fs::metadata(root.join("pagefile.sys"))
        .ok()
        .map(|meta| meta.len())
        .filter(|&size| size != 0);
    let mut awake = 0u64;
    let awake = (unsafe { QueryUnbiasedInterruptTime(&mut awake) } != 0).then_some(awake / 10_000);
    Ok(Sample {
        at_utc: Utc::now(),
        free,
        total,
        available_memory: memory.ullAvailPhys,
        pagefile,
        note: String::new(),
        uptime_ms: Some(unsafe { GetTickCount64() }),
        awake_ms: awake,
    })
}

struct Probe {
    scope: Scope,
    ignored: String,
    exclusions: HashSet<String>,
    partitions: Vec<ReadDir>,
    cluster: u64,
    measure: Observation,
}

impl Probe {
    fn new(scope: Scope, plan: &str, directory: &Path) -> Self {
        let now = Utc::now();
        let mut probe = Self {
            cluster: cluster(Path::new(&scope.path)),
            exclusions: scope.excluded.iter().map(|path| key(path)).collect(),
            ignored: key(&directory.to_string_lossy()),
            measure: Observation {
                at_utc: now,
                started_utc: now,
                plan: plan.into(),
                path: scope.path.clone(),
                allocated: 0,
                logical: 0,
                files: 0,
                errors: 0,
                largest: Vec::with_capacity(FILE_LIMIT),
                note: "Metadata estimate; excludes subfolders with separate rows".into(),
            },
            scope,
            partitions: Vec::new(),
        };
        let path = PathBuf::from(&probe.scope.path);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && !skip(&meta) => probe.descend(&path),
            _ => probe.measure.errors += 1,
        }
        probe
    }

    fn descend(&mut self, path: &Path) {
        if self.partitions.len() < 128
            && let Ok(subtree) = fs::read_dir(path)
        {
            self.partitions.push(subtree);
        } else {
            self.measure.errors += 1;
        }
    }

    fn step(&mut self) -> bool {
        let start = Instant::now();
        for _ in 0..2048 {
            if start.elapsed() >= PROBE_SLICE {
                break;
            }
            let Some(parent) = self.partitions.last_mut() else {
                return true;
            };
            let Some(entry) = parent.next() else {
                self.partitions.pop();
                continue;
            };
            let Ok(entry) = entry else {
                self.measure.errors += 1;
                continue;
            };
            let path = entry.path();
            let key = key(&path.to_string_lossy());
            if self.exclusions.contains(&key) || key == self.ignored {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                self.measure.errors += 1;
                continue;
            };
            if skip(&meta) {
                self.measure.errors += 1;
            } else if meta.is_dir() {
                self.descend(&path);
            } else if meta.is_file() {
                self.measure.files = self.measure.files.saturating_add(1);
                self.measure.logical = self.measure.logical.saturating_add(meta.len());
                let size = scan_allocation(&path, &meta, self.cluster);
                if let Some(size) = size {
                    self.measure.allocated = self.measure.allocated.saturating_add(size);
                    if size >= 1024 * 1024 {
                        let ranked = &mut self.measure.largest;
                        let pos = ranked.partition_point(|entry| entry.allocated > size);
                        if pos < FILE_LIMIT {
                            ranked.insert(
                                pos,
                                FileExample {
                                    path: path.to_string_lossy().into_owned(),
                                    allocated: size,
                                    logical: meta.len(),
                                    allocation_known: true,
                                },
                            );
                            ranked.truncate(FILE_LIMIT);
                        }
                    }
                } else {
                    self.measure.errors += 1;
                }
            }
        }
        self.partitions.is_empty()
    }

    fn finish(mut self, now: DateTime<Utc>) -> Observation {
        self.measure.at_utc = now;
        self.measure
    }
}

pub(crate) struct Watch {
    directory: Handle,
    signal: Handle,
    buffer: Box<[u32; 4096]>,
    operation: Box<OVERLAPPED>,
    pending: bool,
}

impl Watch {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let path = wide(path);
        let directory = Handle::valid(unsafe {
            CreateFileW(
                path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        })
        .context("Monitor changes in the history root")?;
        let signal = Handle::valid(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        let operation = Box::new(OVERLAPPED {
            hEvent: signal.0,
            ..Default::default()
        });
        let mut watcher = Self {
            directory,
            signal,
            buffer: Box::new([0; 4096]),
            operation,
            pending: false,
        };
        watcher.schedule()?;
        Ok(watcher)
    }

    fn schedule(&mut self) -> Result<()> {
        unsafe { ResetEvent(self.signal.0) };
        self.pending = unsafe {
            ReadDirectoryChangesW(
                self.directory.0,
                self.buffer.as_mut_ptr().cast(),
                size_of_val(self.buffer.as_ref()) as u32,
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES
                    | FILE_NOTIFY_CHANGE_SIZE,
                null_mut(),
                self.operation.as_mut(),
                None,
            )
        } != 0;
        if !self.pending {
            return Err(io::Error::last_os_error()).context("Queue directory change notifications");
        }
        Ok(())
    }

    pub(crate) fn consume(&mut self, mut mark: impl FnMut(&OsStr)) -> Result<bool> {
        match unsafe { WaitForSingleObject(self.signal.0, 0) } {
            WAIT_TIMEOUT => return Ok(false),
            WAIT_OBJECT_0 => {}
            _ => return Err(io::Error::last_os_error()).context("Poll directory changes"),
        }
        let mut written = 0;
        let success = unsafe {
            GetOverlappedResult(self.directory.0, self.operation.as_ref(), &mut written, 0)
        };
        self.pending = false;
        if success == 0 {
            return Err(io::Error::last_os_error()).context("Read changed directories");
        }
        let mut gap = written == 0;
        if written != 0 && written as usize <= size_of_val(self.buffer.as_ref()) {
            let words = unsafe {
                std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u16>(), written as usize / 2)
            };
            let u32_at = |position: usize| {
                u32::from(words[position]) | (u32::from(words[position + 1]) << 16)
            };
            let mut offset = 0;
            loop {
                if offset + 6 > words.len() {
                    gap = true;
                    break;
                }
                let next = u32_at(offset) as usize / 2;
                let len = u32_at(offset + 4) as usize / 2;
                let Some(name) = words.get(offset + 6..offset + 6 + len) else {
                    gap = true;
                    break;
                };
                mark(&OsString::from_wide(name));
                if next == 0 {
                    break;
                }
                if next < 6 + len {
                    gap = true;
                    break;
                }
                offset += next;
            }
        }
        self.schedule()?;
        Ok(gap)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.pending {
            let mut ignored = 0;
            unsafe {
                CancelIoEx(self.directory.0, self.operation.as_ref());
                // The Windows request borrows our buffer until cancellation actually completes.
                GetOverlappedResult(self.directory.0, self.operation.as_ref(), &mut ignored, 1);
            }
        }
    }
}

pub fn run(directory: &Path, mut config: Config, lifetime: Option<Duration>) -> Result<()> {
    validate(&mut config)?;
    if !config.enabled {
        return Ok(());
    }
    let (mutex, stop) = events(directory)?;
    let handle = unsafe { CreateMutexW(null(), 1, mutex.as_ptr()) };
    let created = unsafe { GetLastError() } != ERROR_ALREADY_EXISTS;
    let handle = Handle::valid(handle).context("Claim the collector workspace")?;
    if !created {
        return Ok(());
    }
    let _claim = Claim(handle);
    let stop = Handle::valid(unsafe { CreateEventW(null(), 0, 0, stop.as_ptr()) })?;
    unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };

    let time = Instant::now();
    let now = Utc::now();
    let root = PathBuf::from(&config.scopes[0].path);
    let scope_count = config.scopes.len();
    let notifier = Watch::open(&root);
    let mut notification_gap = notifier
        .as_ref()
        .err()
        .map(|_| "Notifications unavailable; periodic measurements remain active".to_owned());
    let mut watch = notifier.ok();
    let mut dirty = vec![true; scope_count];
    let mut measured = vec![None; scope_count];
    // Recover the most recent endpoints without touching the large saved drive index.
    if let Ok(recent) = history::read(
        directory,
        now - chrono::Duration::hours(12),
        now,
        &AtomicBool::new(false),
    ) {
        for change in recent.folder_changes {
            if change.after.plan == config.plan
                && let Some(i) = config
                    .scopes
                    .iter()
                    .position(|scope| key(&scope.path) == key(&change.path))
            {
                measured[i] = Some(change.after.at_utc);
            }
        }
    }
    let mut next_sample = Duration::ZERO;
    let mut next_config = Duration::from_secs(15);
    let mut active: Option<(usize, Probe)> = None;
    let mut last_sample: Option<DateTime<Utc>> = None;
    let mut error = None;
    let mut notify_prefixes: Vec<_> = config
        .scopes
        .iter()
        .enumerate()
        .map(|(i, scope)| (i, key(&scope.path)))
        .collect();
    notify_prefixes.sort_by_key(|(_, path)| std::cmp::Reverse(path.len()));
    let history_prefix = directory.to_string_lossy().to_string();

    let exit = (|| -> Result<()> {
        loop {
            let elapsed = time.elapsed();
            if lifetime.is_some_and(|max| elapsed >= max) {
                return Ok(());
            }
            let now = Utc::now();
            if elapsed >= next_config && lifetime.is_none() {
                if self::config(directory)?.is_some_and(|new| !new.enabled) {
                    return Ok(());
                }
                next_config = elapsed + Duration::from_secs(15);
            }
            if let Some(watcher) = &mut watch {
                match watcher.consume(|relative| {
                    let path = root.join(relative);
                    let path = path.to_string_lossy();
                    if inside(&path, &history_prefix) {
                        return;
                    }
                    let found = notify_prefixes.iter().find(|(_, base)| inside(&path, base));
                    dirty[found.map_or(0, |(index, _)| *index)] = true;
                }) {
                    Ok(false) => {}
                    Ok(true) => {
                        dirty.fill(true);
                        notification_gap = Some(
                            "Change-notification gap; periodic folder measurements remain active"
                                .into(),
                        );
                    }
                    Err(_) => {
                        watch = None;
                        dirty.fill(true);
                        notification_gap = Some(
                            "Notifications stopped; periodic folder measurements remain active"
                                .into(),
                        );
                    }
                }
            }
            if elapsed >= next_sample {
                let result = sample(&root).and_then(|mut point| {
                    if last_sample.is_some_and(|last| {
                        now <= last
                            || (now - last).num_seconds() > (config.sample_seconds * 3) as i64
                    }) {
                        point.note = "Sampling gap: asleep, stopped, or clock changed".into();
                    }
                    history::append(directory, "samples", point.at_utc, &point)?;
                    last_sample = Some(point.at_utc);
                    Ok(())
                });
                error = result
                    .err()
                    .map(|err| format!("Could not save a volume sample: {err:#}"));
                next_sample = elapsed + Duration::from_secs(config.sample_seconds);
                let status = CollectorStatus {
                    pid: std::process::id(),
                    at_utc: now,
                    state: "Running".into(),
                    scanning: active.as_ref().map(|(_, probe)| probe.scope.path.clone()),
                    dirty: dirty.iter().filter(|value| **value).count(),
                    scopes: scope_count,
                    error: error.clone().or_else(|| notification_gap.clone()),
                };
                write_json(&directory.join("status.json"), &status)?;
            }
            if active.is_none() {
                let next = (0..scope_count)
                    .filter(|&i| {
                        measured[i].is_none_or(|last| {
                            let age = now - last;
                            age >= chrono::Duration::hours(config.sweep_hours as i64)
                                || (dirty[i]
                                    && age
                                        >= chrono::Duration::minutes(config.folder_minutes as i64))
                        })
                    })
                    .min_by_key(|&i| measured[i]);
                if let Some(next) = next {
                    dirty[next] = false;
                    active = Some((
                        next,
                        Probe::new(config.scopes[next].clone(), &config.plan, directory),
                    ));
                }
            }
            if active.as_mut().is_some_and(|(_, work)| work.step()) {
                let (i, probe) = active.take().unwrap();
                let result = probe.finish(Utc::now());
                measured[i] = Some(result.at_utc);
                if let Err(err) = history::append(directory, "folders", result.at_utc, &result) {
                    error = Some(format!("Could not save a folder measurement: {err:#}"));
                }
            }
            match unsafe { WaitForSingleObject(stop.0, WAIT_MS) } {
                WAIT_OBJECT_0 => return Ok(()),
                WAIT_TIMEOUT => {}
                _ => return Err(io::Error::last_os_error()).context("Wait for collector stop"),
            }
        }
    })();
    let status = CollectorStatus {
        pid: std::process::id(),
        at_utc: Utc::now(),
        state: "Stopped".into(),
        scanning: None,
        dirty: dirty.iter().filter(|value| **value).count(),
        scopes: scope_count,
        error: exit
            .as_ref()
            .err()
            .map(|err| format!("{err:#}"))
            .or(error)
            .or(notification_gap),
    };
    write_json(&directory.join("status.json"), &status)?;
    exit
}

fn create_config(workspace: &Workspace) -> Result<Config> {
    let known = workspace.open_index()?;
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .context("Find the users' home folder")?;
    let root = known
        .as_ref()
        .map(|index| PathBuf::from(&index.snapshot.root))
        .unwrap_or(home);
    let root = volume(&root)?.to_string_lossy().into_owned();
    let mut scopes = vec![Scope {
        path: root,
        excluded: Vec::new(),
    }];
    if let Some(index) = known {
        let mut remaining: Vec<_> = index
            .snapshot
            .folders
            .iter()
            .filter(|row| {
                row.allocated >= 128 * 1024 * 1024
                    && row.path != scopes[0].path
                    && Path::new(&row.path)
                        .parent()
                        .is_some_and(|p| p == Path::new(&scopes[0].path))
            })
            .collect();
        remaining.sort_unstable_by_key(|row| std::cmp::Reverse(row.allocated));
        scopes.extend(
            remaining
                .into_iter()
                .take(SCOPE_LIMIT - 1)
                .map(|row| Scope {
                    path: row.path.clone(),
                    excluded: Vec::new(),
                }),
        );
    }
    Ok(Config {
        enabled: true,
        sample_seconds: 60,
        folder_minutes: 15,
        sweep_hours: 6,
        scopes,
        plan: String::new(),
    })
}

fn startup_key_access(access: u32) -> Result<RegistryKey> {
    let key = wide(RUN_KEY);
    let mut result: HKEY = null_mut();
    let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, access, &mut result) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32))
            .context("Open Disk Atlas sign-in settings");
    }
    Ok(RegistryKey(result))
}

struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

pub fn starts_with_windows() -> bool {
    let Ok(key) = startup_key_access(KEY_QUERY_VALUE) else {
        return false;
    };
    let name = wide(RUN_NAME);
    unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            null(),
            null_mut(),
            null_mut(),
            null_mut(),
        ) == 0
    }
}

pub fn set_startup(enabled: bool, executable: &Path) -> Result<()> {
    let name = wide(RUN_NAME);
    if enabled {
        let path = wide(RUN_KEY);
        let mut output: HKEY = null_mut();
        let result = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut output,
                null_mut(),
            )
        };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result as i32))
                .context("Open the sign-in setup");
        }
        let key = RegistryKey(output);
        let command = wide(format!("\"{}\" --collector", executable.display()));
        let result = unsafe {
            RegSetValueExW(
                key.0,
                name.as_ptr(),
                0,
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * size_of::<u16>()) as u32,
            )
        };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result as i32))
                .context("Register Disk Atlas at sign-in");
        }
    } else if let Ok(key) = startup_key_access(KEY_SET_VALUE) {
        let result = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
        if result != 0 && result != ERROR_FILE_NOT_FOUND {
            return Err(io::Error::from_raw_os_error(result as i32))
                .context("Remove Disk Atlas from sign-in");
        }
    }
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
struct SeedPlan {
    verified_at_utc: Option<DateTime<Utc>>,
    plan: String,
    import_samples: bool,
    records_sha256: String,
}

fn has_sample_files(directory: &Path) -> Result<bool> {
    let mut found = false;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("samples-") && name.ends_with(".jsonl"))
        {
            ensure!(
                entry.file_type()?.is_file(),
                "Expected a history sample file"
            );
            found = true;
        }
    }
    Ok(found)
}

fn seed(directory: &Path, index: &crate::Index, config: &Config) -> Result<()> {
    let mark = directory.join("seed.json");
    if mark.try_exists()? {
        return Ok(());
    }
    let (mutex, _) = events(directory)?;
    let handle = unsafe { CreateMutexW(null(), 1, mutex.as_ptr()) };
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let claim = Handle::valid(handle)?;
    ensure!(
        !exists,
        "Stop tracking before importing historical measurements"
    );
    let _claim = Claim(claim);
    if mark.try_exists()? {
        return Ok(());
    }
    fs::create_dir_all(directory)?;
    let pending = directory.join("seed.pending.json");
    let previous = read_optional::<SeedPlan>(&pending)?;
    let import_samples = match &previous {
        Some(plan) => plan.import_samples,
        None => !has_sample_files(directory)?,
    };
    let snapshot = &index.snapshot;
    let mut samples = Vec::new();
    if import_samples {
        samples = snapshot.history.clone();
        samples.sort_by_key(|sample| sample.at_utc);
        samples.dedup_by_key(|sample| sample.at_utc);
        for sample in &mut samples {
            sample.pagefile = sample.pagefile.filter(|&bytes| bytes > 0);
            sample.note = "Imported from saved Disk Atlas samples".into();
        }
    }
    let mut folders = Vec::new();
    if let Some(at_utc) = snapshot.verified_at_utc.or(snapshot.captured_at_utc) {
        for scope in &config.scopes {
            let Some(id) = index.row(&scope.path) else {
                continue;
            };
            let measured = &snapshot.folders[id];
            let skipped = scope
                .excluded
                .iter()
                .filter_map(|path| index.row(path))
                .map(|i| &snapshot.folders[i]);
            let [allocated, logical, files, errors] = skipped.fold([0u64; 4], |mut sums, row| {
                for (amount, n) in
                    sums.iter_mut()
                        .zip([row.allocated, row.logical, row.files, row.errors])
                {
                    *amount = amount.saturating_add(n);
                }
                sums
            });
            let record = Observation {
                at_utc,
                started_utc: snapshot.captured_at_utc.unwrap_or(at_utc),
                plan: config.plan.clone(),
                path: scope.path.clone(),
                allocated: measured.allocated.saturating_sub(allocated),
                logical: measured.logical.saturating_sub(logical),
                files: measured.files.saturating_sub(files),
                errors: measured.errors.saturating_sub(errors),
                note: "Imported baseline; subfolders with separate rows are excluded".into(),
                largest: Vec::new(),
            };
            folders.push(record);
        }
    }
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &(&samples, &folders))?;
    let plan = SeedPlan {
        verified_at_utc: snapshot.verified_at_utc,
        plan: config.plan.clone(),
        import_samples,
        records_sha256: format!("{:x}", hash.finalize()),
    };
    if let Some(previous) = previous {
        ensure!(
            previous == plan,
            "Retry the pending history import with the original snapshot and scopes"
        );
    } else {
        write_json(&pending, &plan)?;
    }
    history::import_rows(directory, "samples", &samples, |row| row.at_utc)?;
    history::import_rows(directory, "folders", &folders, |row| row.at_utc)?;
    fs::rename(pending, mark).context("Mark the verified history import complete")
}
pub fn enable(workspace: &Workspace, executable: &Path) -> Result<()> {
    let directory = workspace.history_path();
    let previous = config(&directory)?;
    let mut value = match previous.clone() {
        Some(old) => old,
        None => create_config(workspace)?,
    };
    value.enabled = true;
    validate(&mut value)?;
    if previous.is_none()
        && let Some(index) = workspace.open_index()?
    {
        seed(&directory, &index, &value)?;
    }
    write_json(&directory.join("config.json"), &value)?;
    if !running(&directory) {
        std::process::Command::new(executable)
            .arg("--collector")
            .creation_flags(0x08000000)
            .spawn()
            .context("Start the Disk Atlas collector")?;
    }
    Ok(())
}

pub fn disable(workspace: &Workspace) -> Result<()> {
    let directory = workspace.history_path();
    if let Some(mut value) = config(&directory)? {
        value.enabled = false;
        write_json(&directory.join("config.json"), &value)?;
    }
    stop(&directory)?;
    Ok(())
}

pub fn fixture(root: &Path, sample_seconds: u64) -> Result<Config> {
    let mut value = Config {
        enabled: true,
        sample_seconds,
        folder_minutes: 15,
        sweep_hours: 6,
        scopes: vec![Scope {
            path: root.to_string_lossy().into_owned(),
            excluded: Vec::new(),
        }],
        plan: String::new(),
    };
    validate(&mut value)?;
    Ok(value)
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    fn seed_fixture(workspace: &Workspace) -> Result<(crate::Index, Config)> {
        let config = fixture(workspace.directory(), 1)?;
        let root = &config.scopes[0].path;
        let snapshot = serde_json::from_value(serde_json::json!({
            "Schema": 1, "Root": root, "CapturedAtUtc": "2026-12-01T00:00:00Z",
            "Folders": [{"Path": root, "Allocated": 7, "Logical": 7, "Files": 1, "Errors": 0}],
            "History": [
                {"AtUtc":"2026-11-30T23:59:00Z","Free":1,"Total":9,"AvailableMemory":3,"Pagefile":0},
                {"AtUtc":"2026-12-01T00:00:00Z","Free":2,"Total":9,"AvailableMemory":3,"Pagefile":4}
            ]
        }))?;
        Ok((crate::Index::new(snapshot)?, config))
    }

    #[test]
    fn retry_restores_missing_samples_without_repeating_completed_rows() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let workspace = Workspace::new(scratch.path().to_owned())?;
        let directory = workspace.history_path();
        let (mut index, config) = seed_fixture(&workspace)?;
        let blocked = directory.join("folders-2026-12.jsonl");
        fs::create_dir_all(&blocked)?;
        assert!(seed(&directory, &index, &config).is_err());
        assert!(!directory.join("seed.json").exists());
        let november = directory.join("samples-2026-11.jsonl");
        let december = directory.join("samples-2026-12.jsonl");
        let original = fs::read(&november)?;
        let expected = fs::read(&december)?;
        // Simulate a retry with only the first month durable.
        fs::rename(&december, directory.join("saved-month"))?;
        fs::rename(&blocked, directory.join("unblocked"))?;
        index.snapshot.history[1].free += 1;
        assert!(seed(&directory, &index, &config).is_err());
        assert!(!directory.join("seed.json").exists());
        index.snapshot.history[1].free -= 1;
        seed(&directory, &index, &config)?;
        assert_eq!(fs::read(november)?, original);
        assert_eq!(fs::read(december)?, expected);
        assert_eq!(fs::read_to_string(blocked)?.lines().count(), 1);
        assert!(directory.join("seed.json").is_file());
        Ok(())
    }

    #[test]
    fn explicit_seed_preserves_existing_collection_with_unreadable_default_index() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let workspace = Workspace::new(scratch.path().to_owned())?;
        let directory = workspace.history_path();
        let (index, config) = seed_fixture(&workspace)?;
        let source = scratch.path().join("source.json");
        write_json(&source, &index.snapshot)?;
        write_json(&directory.join("config.json"), &config)?;
        fs::write(workspace.snapshot_path(), b"broken")?;
        let sample = &index.snapshot.history[0];
        history::append(&directory, "samples", sample.at_utc, sample)?;
        let november = directory.join("samples-2026-11.jsonl");
        let original = fs::read(&november)?;
        dispatch(
            OsStr::new("--history-seed"),
            &[source.into_os_string()],
            &workspace,
            None,
        )?;
        assert_eq!(fs::read(november)?, original);
        assert!(!directory.join("samples-2026-12.jsonl").exists());
        assert!(directory.join("folders-2026-12.jsonl").is_file());
        assert!(directory.join("seed.json").is_file());
        Ok(())
    }

    #[test]
    fn collector_keeps_original_workspace_claim_and_bounded_probes() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().join("root");
        fs::create_dir(&root)?;
        fs::write(root.join("sample.bin"), vec![7u8; 12_288])?;
        let directory = scratch.path().join("history");
        let value = fixture(&root, 1)?;
        let (mutex, _) = events(&directory)?;
        let competing = Handle::valid(unsafe { CreateMutexW(null(), 1, mutex.as_ptr()) })?;
        assert!(running(&directory));
        run(&directory, value.clone(), Some(Duration::from_secs(2)))?;
        assert!(!directory.exists());
        unsafe { ReleaseMutex(competing.0) };
        drop(competing);

        run(&directory, value, Some(Duration::from_secs(2)))?;
        let at = Utc::now();
        let report = history::read(
            &directory,
            at - chrono::Duration::minutes(5),
            at,
            &AtomicBool::new(false),
        )?;
        assert!(report.sample_count >= 1);
        assert_eq!(report.collector.unwrap().state, "Stopped");
        assert_eq!(fs::read(root.join("sample.bin"))?, vec![7; 12_288]);
        let month = at.format("%Y-%m");
        let folder = fs::read_to_string(directory.join(format!("folders-{month}.jsonl")))?;
        let measured: Observation = serde_json::from_str(folder.lines().next().unwrap())?;
        assert_eq!(
            (measured.files, measured.logical, measured.errors),
            (1, 12_288, 0)
        );
        assert!(measured.allocated >= 12_288);
        Ok(())
    }
}

/// Route the existing history control switches through the Rust binaries.
pub fn dispatch(
    command: &OsStr,
    args: &[OsString],
    workspace: &Workspace,
    gui: Option<&Path>,
) -> Result<bool> {
    let option = |name: &str| -> Result<Option<&OsStr>> {
        args.iter()
            .position(|arg| arg == name)
            .map(|i| {
                args.get(i + 1)
                    .map(OsString::as_os_str)
                    .context("A history control option needs a value")
            })
            .transpose()
    };
    if command == "--collector" {
        ensure!(
            args.len().is_multiple_of(2)
                && args.iter().step_by(2).all(|arg| [
                    "--history-data",
                    "--history-root",
                    "--run-seconds",
                    "--sample-seconds"
                ]
                .iter()
                .any(|name| arg == *name)),
            "Unsupported collector option"
        );
        let explicit = option("--history-data")?.map(PathBuf::from);
        let root = option("--history-root")?.map(PathBuf::from);
        let lifetime = option("--run-seconds")?
            .map(|s| -> Result<Duration> {
                let seconds: u64 = s
                    .to_str()
                    .context("A numeric duration is required")?
                    .parse()?;
                ensure!(
                    (1..=120).contains(&seconds),
                    "Choose a fixture duration from 1 to 120 seconds"
                );
                Ok(Duration::from_secs(seconds))
            })
            .transpose()?;
        let seconds = option("--sample-seconds")?
            .map(|s| -> Result<u64> {
                Ok(s.to_str()
                    .context("A numeric interval is required")?
                    .parse()?)
            })
            .transpose()?;
        if root.is_some() || lifetime.is_some() || seconds.is_some() {
            ensure!(
                explicit.is_some(),
                "Fixture controls require a separate history directory"
            );
        }
        let directory = explicit.unwrap_or_else(|| workspace.history_path());
        if root.is_some() || lifetime.is_some() || seconds.is_some() {
            // The explicit string guard also covers the common relative/environment aliases.
            // A finite run never reuses an already-created production history store.
            ensure!(
                directory.is_absolute() && !directory.try_exists()?,
                "Choose a new absolute history directory for a collector fixture"
            );
            if let Some(root) = root {
                ensure!(root.is_absolute(), "The fixture folder must be absolute");
                run(&directory, fixture(&root, seconds.unwrap_or(1))?, lifetime)?;
            } else {
                anyhow::bail!("Choose a separate fixture folder with --history-root");
            }
        } else if let Some(config) = config(&directory)? {
            run(&directory, config, None)?;
        }
    } else if command == "--history-enable" {
        ensure!(
            args.is_empty(),
            "--history-enable takes no additional options"
        );
        let executable =
            gui.context("Use the installed Disk Atlas desktop executable to enable collection")?;
        enable(workspace, executable)?;
        set_startup(true, executable)?;
    } else if command == "--history-disable" {
        ensure!(
            args.is_empty(),
            "--history-disable takes no additional options"
        );
        disable(workspace)?;
        set_startup(false, Path::new(""))?;
    } else if command == "--history-seed" {
        ensure!(args.len() == 1, "Use --history-seed SNAPSHOT");
        let index = crate::Index::open(Path::new(&args[0]))?;
        let directory = workspace.history_path();
        let mut value = match config(&directory)? {
            Some(value) => value,
            None => create_config(workspace)?,
        };
        validate(&mut value)?;
        seed(&directory, &index, &value)?;
    } else if command == "--history-status" {
        let target = workspace.history_path();
        let status = read_optional::<CollectorStatus>(&target.join("status.json"))?;
        println!(
            "{}",
            serde_json::json!({
                "running": running(&target), "starts_with_windows": starts_with_windows(),
                "last_state": status.map(|record| record.state),
            })
        );
    } else if command == "--history-stop" {
        // Stop the current process without changing the enabled policy or sign-in registration.
        ensure!(
            args.is_empty(),
            "--history-stop takes no additional options"
        );
        stop(&workspace.history_path())?;
    } else {
        return Ok(false);
    }
    Ok(true)
}
