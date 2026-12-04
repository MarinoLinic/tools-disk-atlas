#[cfg(feature = "desktop")]
pub mod desktop;

pub mod history;
#[cfg(windows)]
pub mod history_windows;
#[cfg(windows)]
pub mod journal;
pub mod manifest;
pub mod review;
pub mod snapshot;
pub mod workspace;

use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Folder {
    pub path: String,
    pub allocated: u64,
    pub logical: u64,
    pub files: u64,
    pub errors: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct KnownFile {
    pub path: String,
    pub allocated: u64,
    pub logical: u64,
    #[serde(default = "allocation_known")]
    pub allocation_known: bool,
}

fn allocation_known() -> bool {
    true
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Snapshot {
    pub schema: u32,
    pub root: String,
    pub folders: Vec<Folder>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub large_files: Vec<KnownFile>,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at_utc: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at_utc: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub access_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal: Option<snapshot::Checkpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<history::Sample>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub verification_notice: String,
}

pub struct Index {
    pub snapshot: Snapshot,
    lookup: HashMap<String, usize>,
    children: Vec<Vec<usize>>,
    parents: Vec<Option<usize>>,
    known_files: Vec<Vec<usize>>,
    file_lookup: HashMap<String, usize>,
}

fn windows_path(path: &str) -> bool {
    path.as_bytes().get(1) == Some(&b':') || path.starts_with(r"\\")
}

fn display_windows_path(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}").into()
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).into()
    }
}

fn key(path: &str) -> String {
    if windows_path(path) {
        display_windows_path(path)
            .trim_end_matches(['/', '\\'])
            .replace('/', "\\")
            .to_lowercase()
    } else if path == "/" {
        "/".into()
    } else {
        path.trim_end_matches('/').into()
    }
}

fn parent(path: &str) -> Option<String> {
    if windows_path(path) {
        let raw = path.trim_end_matches(['/', '\\']);
        let (left, _) = raw.rsplit_once(['/', '\\'])?;
        Some(key(left))
    } else {
        Path::new(path).parent().and_then(|p| p.to_str()).map(key)
    }
}

impl Index {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).context("Open snapshot")?;
        let reader = std::io::BufReader::new(file);
        let snapshot = if path.extension().is_some_and(|e| e == "gz") {
            serde_json::from_reader(GzDecoder::new(reader))?
        } else {
            serde_json::from_reader(reader)?
        };
        Self::new(snapshot)
    }

    pub fn new(snapshot: Snapshot) -> Result<Self> {
        ensure!(
            snapshot.schema == 1,
            "Unsupported Disk Atlas snapshot schema"
        );
        let lookup: HashMap<_, _> = snapshot
            .folders
            .iter()
            .enumerate()
            .map(|(i, r)| (key(&r.path), i))
            .collect();
        ensure!(
            lookup.contains_key(&key(&snapshot.root)),
            "Snapshot has no root row"
        );
        let root_key = key(&snapshot.root);
        let root = lookup[&root_key];
        let separator = if windows_path(&root_key) { '\\' } else { '/' };
        let root_prefix = format!("{}{separator}", root_key.trim_end_matches(separator));
        let indexed_parent = |path: &str| {
            let path_key = key(path);
            if path_key == root_key || !path_key.starts_with(&root_prefix) {
                return None;
            }
            let mut ancestor = parent(&path_key);
            while let Some(path) = ancestor {
                if let Some(&position) = lookup.get(&path) {
                    return Some(position);
                }
                ancestor = parent(&path);
            }
            Some(root)
        };
        let mut children = vec![Vec::new(); snapshot.folders.len()];
        let parents: Vec<_> = snapshot
            .folders
            .iter()
            .map(|row| indexed_parent(&row.path))
            .collect();
        for (position, ancestor) in parents.iter().enumerate() {
            if let Some(ancestor) = ancestor {
                children[*ancestor].push(position);
            }
        }
        for positions in &mut children {
            positions
                .sort_unstable_by_key(|i| (std::cmp::Reverse(snapshot.folders[*i].allocated), *i));
        }
        let mut known_files = vec![Vec::new(); snapshot.folders.len()];
        let mut file_lookup = HashMap::new();
        for (position, file) in snapshot.large_files.iter().enumerate() {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                file_lookup.entry(key(&file.path))
                && let Some(ancestor) = indexed_parent(&file.path)
            {
                entry.insert(position);
                known_files[ancestor].push(position);
            }
        }
        Ok(Self {
            snapshot,
            lookup,
            children,
            parents,
            known_files,
            file_lookup,
        })
    }

    pub fn row(&self, path: &str) -> Option<usize> {
        self.lookup.get(&key(path)).copied()
    }
    pub fn file(&self, path: &str) -> Option<&KnownFile> {
        self.file_lookup
            .get(&key(path))
            .map(|&id| &self.snapshot.large_files[id])
    }
    pub fn children(&self, row: usize) -> &[usize] {
        &self.children[row]
    }
    pub fn known_files(&self, row: usize) -> &[usize] {
        &self.known_files[row]
    }
    pub fn parent(&self, row: usize) -> Option<usize> {
        self.parents[row]
    }
}

#[cfg(unix)]
fn allocation(_: &Path, metadata: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(metadata.blocks().saturating_mul(512))
}

#[cfg(windows)]
fn allocation(path: &Path, _: &Metadata) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{GetLastError, SetLastError},
        Storage::FileSystem::GetCompressedFileSizeW,
    };
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    let slash = u16::from(b'\\');
    let prefix = [slash, slash, u16::from(b'?'), slash];
    let mut name = if raw.starts_with(&prefix) {
        raw
    } else if raw.starts_with(&[slash, slash]) {
        let mut extended: Vec<_> = r"\\?\UNC\".encode_utf16().collect();
        extended.extend_from_slice(&raw[2..]);
        extended
    } else {
        let mut extended = prefix.to_vec();
        extended.extend(raw);
        extended
    };
    name.push(0);
    let mut high = 0;
    unsafe {
        SetLastError(0);
        let low = GetCompressedFileSizeW(name.as_ptr(), &mut high);
        if low == u32::MAX && GetLastError() != 0 {
            None
        } else {
            Some((u64::from(high) << 32) | u64::from(low))
        }
    }
}

#[cfg(windows)]
fn skip(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // Do not enter reparse points or recall cloud/offline directories.
    metadata.file_attributes() & (0x400 | 0x1000 | 0x40000 | 0x400000) != 0
}

#[cfg(not(windows))]
fn skip(metadata: &Metadata) -> bool {
    metadata.file_type().is_symlink()
}

pub(crate) fn scan_allocation(path: &Path, metadata: &Metadata, cluster: u64) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.len() < 1024 * 1024 && metadata.file_attributes() & (0x200 | 0x800) == 0 {
            return Some(metadata.len().div_ceil(cluster).saturating_mul(cluster));
        }
    }
    let _ = cluster;
    allocation(path, metadata)
}

pub fn scan(path: &Path) -> Result<Snapshot> {
    scan_with_cancel(path, &AtomicBool::new(false))
}

pub fn scan_with_cancel(path: &Path, cancel: &AtomicBool) -> Result<Snapshot> {
    ensure!(
        !skip(&fs::symlink_metadata(path)?),
        "Choose a local directory instead of a symlink or offline entry"
    );
    let root = path.canonicalize()?;
    ensure!(root.is_dir(), "Choose a directory to scan");
    let mut snapshot = Snapshot {
        schema: 1,
        root: display_windows_path(&root.to_string_lossy()).into_owned(),
        source: "Rust metadata scan".into(),
        captured_at_utc: Some(chrono::Utc::now()),
        ..Default::default()
    };
    #[cfg(windows)]
    let cluster = history_windows::cluster(&root);
    #[cfg(not(windows))]
    let cluster = 1;
    let mut largest = Vec::<KnownFile>::with_capacity(200);
    let mut root_readable = false;
    let mut stack = vec![(root, None::<usize>)];
    let mut parents = Vec::new();
    while let Some((path, parent)) = stack.pop() {
        ensure!(!cancel.load(Ordering::Relaxed), "Scan canceled");
        let pos = snapshot.folders.len();
        let mut row = Folder {
            path: display_windows_path(&path.to_string_lossy()).into_owned(),
            ..Default::default()
        };
        let mut record_error = |path: &Path, summary: &str| {
            row.errors += 1;
            if snapshot.errors.len() < 1500 {
                snapshot
                    .errors
                    .push(format!("{}: {summary}", path.display()));
            }
        };
        match fs::read_dir(&path) {
            Ok(entries) => {
                root_readable |= parent.is_none();
                for entry in entries {
                    ensure!(!cancel.load(Ordering::Relaxed), "Scan canceled");
                    let Ok(entry) = entry else {
                        record_error(&path, "Could not read directory entry");
                        continue;
                    };
                    let path = entry.path();
                    let Ok(meta) = entry.metadata() else {
                        record_error(&path, "Could not read metadata");
                        continue;
                    };
                    if skip(&meta) {
                        record_error(&path, "Link, reparse point or offline item skipped");
                    } else if meta.is_dir() {
                        stack.push((PathBuf::from(&path), Some(pos)));
                    } else if meta.is_file() {
                        row.files += 1;
                        row.logical = row.logical.saturating_add(meta.len());
                        let allocated = scan_allocation(&path, &meta, cluster);
                        let protected = cfg!(windows)
                            && review::is_windows_system_file(&path.to_string_lossy());
                        if protected || meta.len() >= 50 * 1024 * 1024 {
                            let file = KnownFile {
                                path: display_windows_path(&path.to_string_lossy()).into_owned(),
                                allocated: allocated.unwrap_or(0),
                                logical: meta.len(),
                                allocation_known: allocated.is_some(),
                            };
                            if protected {
                                snapshot.large_files.push(file);
                            } else {
                                let rank =
                                    largest.partition_point(|item| item.allocated > file.allocated);
                                if rank < 200 {
                                    largest.insert(rank, file);
                                    largest.truncate(200);
                                }
                            }
                        }
                        match allocated {
                            Some(bytes) => row.allocated = row.allocated.saturating_add(bytes),
                            None => record_error(&path, "Allocation unavailable"),
                        }
                    }
                }
            }
            Err(_) => record_error(&path, "Directory is unreadable"),
        }
        parents.push(parent);
        snapshot.folders.push(row);
    }
    for i in (0..parents.len()).rev() {
        if let Some(parent) = parents[i] {
            let (left, right) = snapshot.folders.split_at_mut(i);
            let dst = &mut left[parent];
            let src = &right[0];
            dst.files = dst.files.saturating_add(src.files);
            dst.logical = dst.logical.saturating_add(src.logical);
            dst.allocated = dst.allocated.saturating_add(src.allocated);
            dst.errors = dst.errors.saturating_add(src.errors);
        }
    }
    snapshot.large_files.extend(largest);
    snapshot.complete = root_readable;
    #[cfg(not(windows))]
    {
        snapshot.verified_at_utc = Some(chrono::Utc::now());
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scanner_counts_the_tree_without_reading_file_contents() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("child")).unwrap();
        fs::write(root.path().join("child/example.txt"), b"abc").unwrap();
        let index = Index::new(scan(root.path()).unwrap()).unwrap();
        let folder = index.row(&index.snapshot.root).unwrap();
        assert_eq!(index.snapshot.folders[folder].logical, 3);
        assert_eq!(index.snapshot.folders[folder].files, 1);
        assert_eq!(index.children(folder).len(), 1);
    }

    #[test]
    fn reads_windows_parents_without_host_assumptions() {
        let s: Snapshot = serde_json::from_str(r#"{"Schema":1,"Root":"C:\\","Folders":[{"Path":"C:\\","Allocated":10,"Logical":9,"Files":1,"Errors":0},{"Path":"c:\\Users","Allocated":10,"Logical":9,"Files":1,"Errors":0}]}"#).unwrap();
        let index = Index::new(s).unwrap();
        assert_eq!(index.children(index.row(r"C:\").unwrap()), &[1]);
        assert_eq!(index.parent(1), Some(0));
    }

    #[test]
    fn legacy_snapshot_keeps_missing_ancestors_and_protected_files_visible() {
        let snapshot: Snapshot = serde_json::from_str(
            r#"{
            "Schema":1, "Root":"S:\\", "Complete":false,
            "Folders":[
                {"Path":"S:\\","Allocated":100,"Logical":110,"Files":8,"Errors":1},
                {"Path":"s:/Users/Avery","Allocated":40,"Logical":45,"Files":2,"Errors":0},
                {"Path":"\\\\?\\S:\\Windows","Allocated":22,"Logical":27,"Files":3,"Errors":0}
            ],
            "LargeFiles":[
                {"Path":"S:\\pagefile.sys","Allocated":10,"Logical":10},
                {"Path":"S:\\hiberfil.sys","Allocated":0,"Logical":14,"AllocationKnown":false}
            ]
        }"#,
        )
        .unwrap();
        let index = Index::new(snapshot).unwrap();
        let root = index.row(r"S:\").unwrap();
        assert_eq!(
            index.parent(index.row(r"S:\Users\Avery").unwrap()),
            Some(root)
        );
        assert_eq!(index.parent(index.row(r"S:\Windows").unwrap()), Some(root));
        let entries = crate::review::entries(&index, root);
        let pagefile = entries
            .iter()
            .find(|entry| entry.name == "pagefile.sys")
            .unwrap();
        assert!(pagefile.role == crate::review::Role::System);
        assert_eq!(pagefile.allocated, Some(10));
        let hibernate = entries
            .iter()
            .find(|entry| entry.name == "hiberfil.sys")
            .unwrap();
        assert_eq!(hibernate.allocated, None);
        assert_eq!(hibernate.logical, Some(14));
        assert_eq!(entries.last().unwrap().allocated, Some(28));
    }
}
