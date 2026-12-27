use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Metadata},
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};

#[derive(Debug, Deserialize, Serialize)]
pub struct Manifest {
    schema_version: u32,
    root: String,
    captured_at_utc: DateTime<Utc>,
    pub sha256: bool,
    entries: BTreeMap<String, Entry>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Entry {
    Directory,
    File {
        logical_bytes: u64,
        allocated_bytes: Option<u64>,
        modified_at: Option<DateTime<Utc>>,
        identity: Option<String>,
        sha256: Option<String>,
        hash_error: Option<String>,
    },
    Skipped {
        reason: String,
        subtree: bool,
    },
}

impl Entry {
    fn skipped(reason: impl ToString, subtree: bool) -> Self {
        Self::Skipped {
            reason: reason.to_string(),
            subtree,
        }
    }

    fn blocks_descendants(&self) -> bool {
        matches!(self, Self::Skipped { subtree: true, .. })
    }
}

fn name(root: &Path, path: &Path) -> Result<String> {
    let relative = path.strip_prefix(root)?;
    let parts = relative
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()
        .with_context(|| format!("Incomplete manifest: path is not valid Unicode: {relative:?}"))?;
    Ok(parts.join("/"))
}

#[cfg(windows)]
fn open_local(path: &Path, read: bool) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    };
    let mut options = File::options();
    options.custom_flags(FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT);
    if read {
        options.read(true).share_mode(FILE_SHARE_READ);
    } else {
        options.access_mode(0);
    }
    options.open(path)
}

#[cfg(windows)]
fn file_details(file: &File, _: &Metadata) -> (Option<String>, Option<u64>) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FILE_STANDARD_INFO, FileIdInfo, FileStandardInfo,
        GetFileInformationByHandleEx,
    };
    let mut id = FILE_ID_INFO::default();
    let mut standard = FILE_STANDARD_INFO::default();
    let handle = file.as_raw_handle();
    let identity = (unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } != 0)
        .then(|| {
            format!(
                "windows:{:016x}:{:032x}",
                id.VolumeSerialNumber,
                u128::from_be_bytes(id.FileId.Identifier)
            )
        });
    let allocated = (unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            (&mut standard as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } != 0)
        .then(|| u64::try_from(standard.AllocationSize).ok())
        .flatten();
    (identity, allocated)
}

#[cfg(not(windows))]
fn open_local(path: &Path, _: bool) -> std::io::Result<File> {
    File::open(path)
}

#[cfg(unix)]
fn file_details(_: &File, metadata: &Metadata) -> (Option<String>, Option<u64>) {
    use std::os::unix::fs::MetadataExt;
    (
        Some(format!("unix:{}:{}", metadata.dev(), metadata.ino())),
        Some(metadata.blocks().saturating_mul(512)),
    )
}

#[cfg(not(any(unix, windows)))]
fn file_details(_: &File, _: &Metadata) -> (Option<String>, Option<u64>) {
    (None, None)
}

fn local_metadata(file: &File) -> Result<Metadata> {
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && !crate::skip(&metadata),
        "Item became a link, reparse point, offline file or unsupported type"
    );
    Ok(metadata)
}

fn digest(path: &Path, metadata: &Metadata, identity: Option<&str>) -> Result<String> {
    let mut file = open_local(path, true)?;
    let before = local_metadata(&file)?;
    ensure!(
        before.len() == metadata.len()
            && before.modified()? == metadata.modified()?
            && file_details(&file, &before).0.as_deref() == identity,
        "File changed before hashing"
    );
    let mut hash = Sha256::new();
    let count = std::io::copy(&mut file, &mut hash)?;
    let after = local_metadata(&file)?;
    ensure!(
        count == before.len()
            && after.len() == before.len()
            && after.modified()? == before.modified()?,
        "File changed while hashing"
    );
    Ok(format!("{:x}", hash.finalize()))
}

fn file_entry(
    path: &Path,
    #[cfg_attr(windows, allow(unused_variables))] metadata: Metadata,
    hash: bool,
) -> Result<Entry> {
    #[cfg(windows)]
    let (metadata, identity, allocated_bytes) = {
        let file = open_local(path, false)?;
        let metadata = local_metadata(&file)?;
        let (identity, allocated_bytes) = file_details(&file, &metadata);
        (metadata, identity, allocated_bytes)
    };
    #[cfg(unix)]
    let (identity, allocated_bytes) = {
        use std::os::unix::fs::MetadataExt;
        (
            Some(format!("unix:{}:{}", metadata.dev(), metadata.ino())),
            Some(metadata.blocks().saturating_mul(512)),
        )
    };
    #[cfg(not(any(unix, windows)))]
    let (identity, allocated_bytes) = (None::<String>, None);
    let (sha256, hash_error) = if hash {
        match digest(path, &metadata, identity.as_deref()) {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(format!("{error:#}"))),
        }
    } else {
        (None, None)
    };
    Ok(Entry::File {
        logical_bytes: metadata.len(),
        allocated_bytes,
        modified_at: metadata.modified().ok().map(DateTime::from),
        identity,
        sha256,
        hash_error,
    })
}

fn safe_root(path: &Path) -> Result<PathBuf> {
    let full = std::path::absolute(path)?;
    for ancestor in full.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        let metadata = fs::symlink_metadata(ancestor)
            .with_context(|| format!("Read directory metadata for {}", ancestor.display()))?;
        ensure!(
            metadata.is_dir() && !crate::skip(&metadata),
            "Choose a resident directory without link, reparse or offline ancestors: {}",
            ancestor.display()
        );
    }
    full.canonicalize().context("Resolve manifest root")
}

pub fn capture(path: &Path, sha256: bool) -> Result<Manifest> {
    let root = safe_root(path)?;
    let root_name = root
        .to_str()
        .context("Incomplete manifest: root is not valid Unicode")?;
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.clone()];
    let captured_at_utc = Utc::now();
    while let Some(folder) = pending.pop() {
        let list = match fs::symlink_metadata(&folder).and_then(|metadata| {
            if !metadata.is_dir() || crate::skip(&metadata) {
                return Err(std::io::Error::other(
                    "Directory became a link, reparse point or offline item",
                ));
            }
            fs::read_dir(&folder)
        }) {
            Ok(list) => list,
            Err(error) => {
                entries.insert(name(&root, &folder)?, Entry::skipped(error, true));
                continue;
            }
        };
        for item in list {
            let item = match item {
                Ok(item) => item,
                Err(error) => {
                    entries.insert(name(&root, &folder)?, Entry::skipped(error, true));
                    continue;
                }
            };
            let path = item.path();
            let key = name(&root, &path)?;
            let std::collections::btree_map::Entry::Vacant(slot) = entries.entry(key) else {
                anyhow::bail!("Incomplete manifest: duplicate path {path:?}");
            };
            let entry = match item.metadata() {
                Ok(metadata) if crate::skip(&metadata) => {
                    Entry::skipped("Link, reparse point or offline item", true)
                }
                Ok(metadata) if metadata.is_dir() => {
                    pending.push(path.clone());
                    Entry::Directory
                }
                Ok(metadata) if metadata.is_file() => file_entry(&path, metadata, sha256)
                    .unwrap_or_else(|error| Entry::skipped(error, false)),
                Ok(_) => Entry::skipped("Unsupported file type", false),
                Err(error) => Entry::skipped(error, true),
            };
            slot.insert(entry);
        }
    }
    Ok(Manifest {
        schema_version: 1,
        root: crate::display_windows_path(root_name).into_owned(),
        captured_at_utc,
        sha256,
        entries,
    })
}

pub fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(temp.as_file_mut());
        serde_json::to_writer(&mut writer, value)?;
        writeln!(writer)?;
        writer.flush()?;
    }
    temp.persist_noclobber(path)
        .with_context(|| format!("Publish new manifest at {}", path.display()))?;
    Ok(())
}

pub fn load(path: &Path) -> Result<Manifest> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path = safe_root(parent)?.join(path.file_name().context("Provide a manifest JSON file")?);
    let metadata = fs::symlink_metadata(&path)?;
    ensure!(
        metadata.is_file() && !crate::skip(&metadata),
        "Choose a resident manifest JSON file"
    );
    let file = open_local(&path, true)?;
    local_metadata(&file)?;
    let manifest: Manifest = serde_json::from_reader(BufReader::new(file))?;
    ensure!(
        manifest.schema_version == 1,
        "Unsupported folder manifest version"
    );
    Ok(manifest)
}

#[derive(Serialize)]
pub struct Comparison<'a> {
    schema_version: u32,
    before_root: &'a str,
    after_root: &'a str,
    before_captured_at: DateTime<Utc>,
    after_captured_at: DateTime<Utc>,
    counts: BTreeMap<&'static str, usize>,
    entries: Vec<Difference<'a>>,
}

impl Comparison<'_> {
    pub fn counts(&self) -> &BTreeMap<&'static str, usize> {
        &self.counts
    }
}

#[derive(Serialize)]
struct Difference<'a> {
    path: &'a str,
    status: &'static str,
    storage_identity: Option<&'static str>,
    before: Option<&'a Entry>,
    after: Option<&'a Entry>,
}

fn obscured(entries: &BTreeMap<String, Entry>, path: &str) -> bool {
    entries.get("").is_some_and(Entry::blocks_descendants)
        || path.match_indices('/').any(|(index, _)| {
            entries
                .get(&path[..index])
                .is_some_and(Entry::blocks_descendants)
        })
}

pub fn compare<'a>(before: &'a Manifest, after: &'a Manifest) -> Comparison<'a> {
    let mut counts = BTreeMap::new();
    let paths: BTreeSet<_> = before.entries.keys().chain(after.entries.keys()).collect();
    let entries = paths
        .into_iter()
        .map(|path| {
            let left = before.entries.get(path);
            let right = after.entries.get(path);
            let mut storage_identity = None;
            let status = match (left, right) {
                (Some(Entry::Skipped { .. }), _) | (_, Some(Entry::Skipped { .. })) => "skipped",
                (None, _) if obscured(&before.entries, path) => "skipped",
                (_, None) if obscured(&after.entries, path) => "skipped",
                (None, _) => "extra",
                (_, None) => "missing",
                (Some(Entry::Directory), Some(Entry::Directory)) => "directory_match",
                (
                    Some(Entry::File {
                        logical_bytes: a_size,
                        modified_at: a_time,
                        identity: a_id,
                        sha256: a_hash,
                        hash_error: a_error,
                        ..
                    }),
                    Some(Entry::File {
                        logical_bytes: b_size,
                        modified_at: b_time,
                        identity: b_id,
                        sha256: b_hash,
                        hash_error: b_error,
                        ..
                    }),
                ) => {
                    storage_identity = Some(match (a_id, b_id) {
                        (Some(a), Some(b)) if a == b => "shared_file_id",
                        (Some(_), Some(_)) => "different_file_ids",
                        _ => "unknown",
                    });
                    match (a_hash, b_hash) {
                        (Some(a), Some(b)) if a == b && a_size == b_size => "verified_match",
                        (Some(_), Some(_)) => "changed",
                        _ if a_size != b_size => "changed",
                        _ if a_error.is_some() || b_error.is_some() => "skipped",
                        _ if a_time.is_some() && a_time == b_time => "metadata_match",
                        _ if a_time.is_some() && b_time.is_some() => "metadata_changed",
                        _ => "unverified",
                    }
                }
                _ => "changed",
            };
            *counts.entry(status).or_default() += 1;
            Difference {
                path: if path.is_empty() { "." } else { path },
                status,
                storage_identity,
                before: left,
                after: right,
            }
        })
        .collect();
    Comparison {
        schema_version: 1,
        before_root: &before.root,
        after_root: &after.root,
        before_captured_at: before.captured_at_utc,
        after_captured_at: after.captured_at_utc,
        counts,
        entries,
    }
}

#[cfg(all(test, any(windows, unix)))]
mod tests {
    use super::*;

    #[test]
    fn unrepresentable_name_cannot_shadow_a_replacement_character() -> Result<()> {
        let sandbox = tempfile::tempdir()?;
        let root = sandbox.path().canonicalize()?;
        fs::write(root.join("\u{fffd}"), b"valid")?;
        #[cfg(unix)]
        let invalid = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(vec![0xff]);
        #[cfg(windows)]
        let invalid =
            <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[0xd800]);
        fs::write(root.join(invalid), b"other")?;
        let error = capture(&root, false).unwrap_err();
        assert!(error.to_string().contains("Incomplete manifest"));
        Ok(())
    }

    #[test]
    fn content_and_file_identity_are_independent() -> Result<()> {
        let sandbox = tempfile::tempdir()?;
        let root = sandbox.path();
        // On macOS, the system's temporary-directory path can pass through a symlink.
        #[cfg(unix)]
        let root = root.canonicalize()?;
        let before = root.join("before");
        let after = root.join("after");
        fs::create_dir(&before)?;
        fs::create_dir(&after)?;
        fs::write(before.join("copy"), b"same")?;
        fs::copy(before.join("copy"), after.join("copy"))?;
        fs::write(before.join("link"), b"same")?;
        fs::hard_link(before.join("link"), after.join("link"))?;
        fs::write(before.join("changed"), b"old")?;
        fs::write(after.join("changed"), b"new")?;

        let before = capture(&before, true)?;
        let after = capture(&after, true)?;
        let report = compare(&before, &after);
        assert_eq!(report.counts()["verified_match"], 2);
        assert_eq!(report.counts()["changed"], 1);
        for (path, identity) in [("copy", "different_file_ids"), ("link", "shared_file_id")] {
            let item = report
                .entries
                .iter()
                .find(|item| item.path == path)
                .unwrap();
            assert_eq!(item.storage_identity, Some(identity));
        }
        Ok(())
    }
}
