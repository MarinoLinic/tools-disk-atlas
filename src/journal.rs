//! Read-only NTFS change-journal access. Persistent cursors only advance
//! after the caller has finished reconciling every affected subtree.
use crate::snapshot::Checkpoint;
use crate::{display_windows_path, key, workspace::inside};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0,
        FileIdType, GetFileInformationByHandle, GetFinalPathNameByHandleW, GetVolumeInformationW,
        GetVolumePathNameW, OpenFileById,
    },
    System::{
        IO::DeviceIoControl,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

const QUERY: u32 = 0x000900F4;
const READ: u32 = 0x000900BB;
const READ_UNPRIVILEGED: u32 = 0x000903AB;
const GENERIC_READ: u32 = 0x80000000;
const SHARE_ALL: u32 = 7;
const OPEN_EXISTING: u32 = 3;
const METADATA_OPEN: u32 = 0x02000000 | 0x00200000 | 0x00100000;
const DIRECTORY: u32 = 0x10;
const HARDLINK: u32 = 0x0001_0000;
const CLOSE: u32 = 0x8000_0000;
const DELETE: u32 = 0x0000_0200;
const DATA_REASONS: u32 = 0x00000077 | 0x00008000 | 0x00020000 | 0x00040000 | 0x00100000;
const MAX_RECORDS: usize = 250_000;
const MAX_PARENTS: usize = 5_000;
const MAX_CHECKS: usize = 25_000;

#[derive(Debug)]
pub struct Changes {
    pub checkpoint: Checkpoint,
    pub folders: Vec<String>,
    pub records: usize,
}

struct Handle(HANDLE);

impl Handle {
    fn result(value: HANDLE) -> io::Result<Self> {
        if value == INVALID_HANDLE_VALUE || value.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(value))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

fn open(path: impl AsRef<OsStr>, access: u32, flags: u32) -> io::Result<Handle> {
    let path = wide(path);
    Handle::result(unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            SHARE_ALL,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        )
    })
}

struct Journal {
    root: String,
    volume: Handle,
    unprivileged: bool,
}

#[derive(Clone, Copy)]
struct Stamp {
    id: u64,
    first: i64,
    next: i64,
    lowest: i64,
}

pub fn access_mode() -> Result<&'static str> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error()).context("Read the current Windows access mode");
    }
    let token = Handle::result(token)?;
    let mut info = TOKEN_ELEVATION::default();
    let mut returned = 0;
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            std::ptr::from_mut(&mut info).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("Read Windows token elevation");
    }
    Ok(if info.TokenIsElevated != 0 {
        "Administrator"
    } else {
        "Standard"
    })
}

impl Journal {
    fn open(root: &Path) -> Result<Self> {
        let absolute = std::path::absolute(root)?;
        let root = display_windows_path(&absolute.to_string_lossy()).into_owned();
        ensure!(
            absolute.is_dir(),
            "The saved scan folder is no longer available"
        );
        let drive = absolute
            .ancestors()
            .last()
            .context("Find the scan volume")?;
        let drive = display_windows_path(&drive.to_string_lossy()).into_owned();
        ensure!(
            drive.len() == 3 && drive.as_bytes()[1] == b':',
            "Journal verification requires a local drive letter"
        );
        let name = wide(&drive);
        let mut system = [0u16; 32];
        if unsafe {
            GetVolumeInformationW(
                name.as_ptr(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                system.as_mut_ptr(),
                system.len() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("Inspect the scan volume");
        }
        let system = String::from_utf16_lossy(
            &system[..system.iter().position(|&v| v == 0).unwrap_or(system.len())],
        );
        ensure!(system == "NTFS", "Journal verification requires NTFS");
        let name = wide(&root);
        let mut actual = vec![0u16; 32768];
        if unsafe { GetVolumePathNameW(name.as_ptr(), actual.as_mut_ptr(), actual.len() as u32) }
            == 0
        {
            return Err(io::Error::last_os_error()).context("Resolve the scan volume");
        }
        let actual = String::from_utf16_lossy(
            &actual[..actual.iter().position(|&v| v == 0).unwrap_or(actual.len())],
        );
        ensure!(
            actual.eq_ignore_ascii_case(&drive),
            "Mounted folders require their own baseline"
        );
        match open(format!(r"\\.\{}", &drive[..2]), GENERIC_READ, 0) {
            Ok(volume) => Ok(Self {
                root,
                volume,
                unprivileged: false,
            }),
            Err(_) => {
                // The unprivileged control code needs a root directory handle.
                let volume = open(&drive, GENERIC_READ, METADATA_OPEN)
                    .context("Open the NTFS journal root")?;
                Ok(Self {
                    root,
                    volume,
                    unprivileged: true,
                })
            }
        }
    }

    fn control(&self, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<usize> {
        let mut used = 0;
        let ptr = if input.is_empty() {
            null()
        } else {
            input.as_ptr().cast()
        };
        if unsafe {
            DeviceIoControl(
                self.volume.0,
                code,
                ptr,
                input.len() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut used,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(used as usize)
    }

    fn query(&self) -> Result<Stamp> {
        let mut bytes = [0; 128];
        let used = self
            .control(QUERY, &[], &mut bytes)
            .context("Read the NTFS journal bounds")?;
        ensure!(used >= 56, "The change journal returned incomplete bounds");
        Ok(Stamp {
            id: u64_at(&bytes, 0),
            first: i64_at(&bytes, 8),
            next: i64_at(&bytes, 16),
            lowest: i64_at(&bytes, 24),
        })
    }

    fn by_id(&self, reference: u64) -> io::Result<Handle> {
        let entry = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 {
                FileId: reference as i64,
            },
        };
        Handle::result(unsafe {
            OpenFileById(self.volume.0, &entry, 0, SHARE_ALL, null(), METADATA_OPEN)
        })
    }

    fn resolve(&self, reference: u64) -> Result<String> {
        let file = self
            .by_id(reference)
            .context("Resolve the changed directory ID")?;
        let mut text = vec![0u16; 512];
        let mut written =
            unsafe { GetFinalPathNameByHandleW(file.0, text.as_mut_ptr(), text.len() as u32, 0) }
                as usize;
        if written >= text.len() {
            ensure!(
                written <= 32768,
                "A changed directory path exceeds the supported range"
            );
            text.resize(written + 1, 0);
            written = unsafe {
                GetFinalPathNameByHandleW(file.0, text.as_mut_ptr(), text.len() as u32, 0)
            } as usize;
        }
        ensure!(
            written > 0 && written < text.len(),
            "A changed directory no longer resolves"
        );
        let text =
            String::from_utf16(&text[..written]).context("Decode the changed directory path")?;
        let normalized = display_windows_path(&text);
        ensure!(
            normalized.len() >= 3 && normalized.as_bytes()[1] == b':',
            "A changed directory has no local drive letter"
        );
        if normalized.len() == 3 {
            Ok(normalized.into_owned())
        } else {
            Ok(normalized.trim_end_matches('\\').to_owned())
        }
    }

    fn links(&self, reference: u64, path: Option<&Path>) -> io::Result<u32> {
        let first = self.by_id(reference).and_then(|handle| file_info(&handle));
        if let Ok(info) = &first {
            return Ok(info.nNumberOfLinks);
        }
        let failure = first.err().unwrap();
        if let Some(path) = path
            && let Ok(handle) = open(path, 0, METADATA_OPEN)
            && let Ok(info) = file_info(&handle)
            && file_reference(&info) == reference
        {
            return Ok(info.nNumberOfLinks);
        }
        Err(failure)
    }
}

fn file_info(handle: &Handle) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut meta = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(handle.0, &mut meta) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(meta)
    }
}

fn file_reference(info: &BY_HANDLE_FILE_INFORMATION) -> u64 {
    (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow)
}

impl Stamp {
    fn checkpoint(self, at: DateTime<Utc>) -> Checkpoint {
        Checkpoint {
            journal_id: self.id,
            next_usn: self.next,
            captured_at_utc: Some(at),
        }
    }
}

fn u64_at(value: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(value[offset..offset + 8].try_into().unwrap())
}
fn i64_at(value: &[u8], offset: usize) -> i64 {
    u64_at(value, offset) as i64
}
fn u32_at(value: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(value[offset..offset + 4].try_into().unwrap())
}
fn u16_at(value: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(value[offset..offset + 2].try_into().unwrap())
}

pub fn capture(root: &Path) -> Result<Checkpoint> {
    Ok(Journal::open(root)?.query()?.checkpoint(Utc::now()))
}

pub fn changes(root: &Path, checkpoint: &Checkpoint, canceled: &AtomicBool) -> Result<Changes> {
    let journal = Journal::open(root)?;
    let initial = journal.query()?;
    let boundary = Utc::now();
    ensure!(
        checkpoint.journal_id == initial.id,
        "Windows replaced the change journal"
    );
    ensure!(
        (initial.first.max(initial.lowest)..=initial.next).contains(&checkpoint.next_usn),
        "The saved journal checkpoint is no longer available"
    );
    let root_reference = open(&journal.root, 0, METADATA_OPEN)
        .and_then(|handle| file_info(&handle))
        .ok()
        .map(|info| file_reference(&info));
    let mut next = checkpoint.next_usn;
    let mut records = 0;
    let mut input = [0u8; 48];
    let mut output = vec![0u8; 128 * 1024];
    input[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    input[32..40].copy_from_slice(&initial.id.to_le_bytes());
    input[40..42].copy_from_slice(&2u16.to_le_bytes());
    input[42..44].copy_from_slice(&2u16.to_le_bytes());
    let mut parents = HashMap::new();
    let mut affected = HashMap::<String, String>::new();
    let mut checked = HashSet::new();
    let mut removed = HashSet::new();
    let mut unresolved = HashSet::new();
    while next < initial.next {
        ensure!(
            !canceled.load(Ordering::Relaxed),
            "Journal verification canceled"
        );
        input[..8].copy_from_slice(&next.to_le_bytes());
        let bytes = journal
            .control(
                if journal.unprivileged {
                    READ_UNPRIVILEGED
                } else {
                    READ
                },
                &input,
                &mut output,
            )
            .context("Read the NTFS journal")?;
        ensure!(
            bytes >= 8,
            "The change journal returned an incomplete response"
        );
        let continuation = i64_at(&output, 0);
        ensure!(
            continuation > next,
            "The change journal did not reach its boundary"
        );
        let mut offset = 8;
        while offset < bytes {
            ensure!(
                !canceled.load(Ordering::Relaxed),
                "Journal verification canceled"
            );
            ensure!(
                bytes - offset >= 8,
                "The change journal returned a truncated record"
            );
            let len = u32_at(&output, offset) as usize;
            let version = u16_at(&output, offset + 4);
            ensure!(
                (60..=bytes - offset).contains(&len) && version == 2,
                "This journal version cannot be reconciled"
            );
            let record = &output[offset..offset + len];
            let usn = i64_at(record, 24);
            if usn >= initial.next {
                break;
            }
            ensure!(
                usn >= next,
                "The change journal returned an out-of-range record"
            );
            offset += len;
            records += 1;
            ensure!(
                records <= MAX_RECORDS,
                "Too many changes are pending for incremental verification"
            );
            let reason = u32_at(record, 40);
            if reason & !CLOSE == 0 {
                continue;
            }
            let reference = u64_at(record, 8);
            if reason & DELETE != 0 {
                removed.insert(reference);
            }
            ensure!(
                reason & HARDLINK == 0,
                "A hard-link change requires a fresh baseline"
            );

            let parent_id = u64_at(record, 16);
            if !parents.contains_key(&parent_id) {
                ensure!(
                    parents.len() < MAX_PARENTS,
                    "Too many folders changed for incremental verification"
                );
                let resolved = journal.resolve(parent_id)?;
                parents.insert(parent_id, resolved);
            }
            let parent = &parents[&parent_id];
            if u32_at(record, 52) & DIRECTORY == 0
                && reason & DATA_REASONS != 0
                && checked.insert(reference)
            {
                ensure!(
                    checked.len() <= MAX_CHECKS,
                    "Too many files changed for shared-file verification"
                );
                let name_len = u16_at(record, 56) as usize;
                let name_offset = u16_at(record, 58) as usize;
                ensure!(
                    name_len == 0
                        || (name_offset >= 60
                            && name_len.is_multiple_of(2)
                            && name_offset + name_len <= len),
                    "The change journal returned an invalid filename"
                );
                let path = if name_len == 0 {
                    None
                } else {
                    let name: Vec<_> = record[name_offset..name_offset + name_len]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                        .collect();
                    let name = String::from_utf16_lossy(&name);
                    (!name.contains(['\\', '/', '\0']) && name != "." && name != "..")
                        .then(|| Path::new(parent).join(name))
                };
                match journal.links(reference, path.as_deref()) {
                    Ok(links) if links > 1 => {
                        bail!("A changed file shares hard links; verify with a new baseline")
                    }
                    Ok(_) => {}
                    Err(e)
                        if reason & DELETE == 0
                            && !matches!(e.raw_os_error(), Some(2 | 3 | 1168)) =>
                    {
                        unresolved.insert(reference);
                    }
                    Err(_) => {}
                }
            }
            if Some(reference) == root_reference {
                affected
                    .entry(key(&journal.root))
                    .or_insert_with(|| journal.root.clone());
            } else if inside(parent, &journal.root) {
                affected
                    .entry(key(parent))
                    .or_insert_with(|| parent.clone());
            }
        }
        next = continuation.min(initial.next);
    }
    let final_stamp = journal.query()?;
    ensure!(
        final_stamp.id == initial.id && initial.next >= final_stamp.first.max(final_stamp.lowest),
        "The change journal was replaced or wrapped during verification"
    );
    ensure!(
        unresolved.is_subset(&removed),
        "A changed file's shared-link status could not be verified"
    );
    let mut folders: Vec<_> = affected.into_values().collect();
    folders.sort_by_key(|path| (path.len(), path.clone()));
    let mut minimal: Vec<String> = Vec::new();
    for folder in folders {
        if !minimal.iter().any(|ancestor| inside(&folder, ancestor)) {
            minimal.push(folder);
        }
    }
    // Commit the frozen boundary only; later events remain pending.
    Ok(Changes {
        checkpoint: initial.checkpoint(boundary),
        folders: minimal,
        records,
    })
}
