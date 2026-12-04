use crate::{Index, Snapshot, key};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env, fs,
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn local() -> Result<Self> {
        if let Some(path) = env::var_os("DISK_ATLAS_DATA_DIR") {
            return Self::new(PathBuf::from(path));
        }
        #[cfg(windows)]
        let path = env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("DiskAtlas"));
        #[cfg(target_os = "macos")]
        let path = env::var_os("HOME")
            .map(|base| PathBuf::from(base).join("Library/Application Support/DiskAtlas"));
        #[cfg(all(not(windows), not(target_os = "macos")))]
        let path = env::var_os("XDG_DATA_HOME")
            .map(|base| PathBuf::from(base).join("disk-atlas"))
            .or_else(|| {
                env::var_os("HOME").map(|base| PathBuf::from(base).join(".local/share/disk-atlas"))
            });
        Self::new(path.context("The local application data directory is unavailable")?)
    }

    pub fn new(root: PathBuf) -> Result<Self> {
        ensure!(
            root.is_absolute(),
            "The Disk Atlas data directory must be absolute"
        );
        Ok(Self { root })
    }

    #[cfg(windows)]
    pub fn installed_executable(&self) -> Result<PathBuf> {
        let base = env::var_os("LOCALAPPDATA").context("Local application data is unavailable")?;
        let local = PathBuf::from(base).join("DiskAtlas");
        ensure!(
            key(&self.root.to_string_lossy()) == key(&local.to_string_lossy()),
            "Startup controls are available for the default workspace"
        );
        Ok(local.join("app/DiskAtlas.exe"))
    }

    #[cfg(windows)]
    pub(crate) fn directory(&self) -> &Path {
        &self.root
    }

    pub fn snapshot_path(&self) -> PathBuf {
        self.root.join("snapshot.json.gz")
    }

    pub fn history_path(&self) -> PathBuf {
        self.root.join("history")
    }

    pub fn open_index(&self) -> Result<Option<Index>> {
        let path = self.snapshot_path();
        if path.try_exists()? {
            Ok(Some(
                Index::open(&path).context("Read the saved Disk Atlas index")?,
            ))
        } else {
            Ok(None)
        }
    }

    pub fn save_snapshot(&self, snapshot: &Snapshot) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        let path = self.snapshot_path();
        let work = stage_snapshot(&path, snapshot)?;
        let archive = self.root.join("snapshot-before-rust.json.gz");
        if path.try_exists()? && !archive.try_exists()? {
            let mut source = fs::File::open(&path)?;
            let mut staged_archive = tempfile::NamedTempFile::new_in(&self.root)?;
            std::io::copy(&mut source, staged_archive.as_file_mut())?;
            staged_archive.as_file().sync_all()?;
            if let Err(error) = staged_archive.persist_noclobber(&archive)
                && error.error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(error).context("Preserve the first saved baseline");
            }
        }
        work.persist(&path)
            .with_context(|| format!("Save {}", path.display()))?;
        Ok(())
    }

    pub fn settings(&self) -> Result<Settings> {
        read_optional(&self.root.join("settings.json"))?.map_or_else(|| Ok(Settings::default()), Ok)
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        settings.validate()?;
        write_json(&self.root.join("settings.json"), settings)
    }

    pub fn reviews(&self) -> Result<Vec<ReviewedCandidate>> {
        read_optional(&self.root.join("review-candidates.json")).map(Option::unwrap_or_default)
    }

    pub fn apps(&self) -> Result<Vec<AppRecord>> {
        read_optional(&self.root.join("app-inventory.json")).map(Option::unwrap_or_default)
    }

    pub fn details(&self) -> Result<Vec<FolderDetail>> {
        read_optional(&self.root.join("folder-details.json")).map(Option::unwrap_or_default)
    }
}

pub(crate) fn read_optional<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Open {}", path.display())),
    };
    let mut reader = BufReader::new(file);
    if reader.fill_buf()?.starts_with(b"\xEF\xBB\xBF") {
        reader.consume(3);
    }
    Ok(Some(
        serde_json::from_reader(reader).with_context(|| format!("Read {}", path.display()))?,
    ))
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(file.as_file_mut(), value)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("Save {}", path.display()))?;
    Ok(())
}

#[derive(Deserialize)]
struct AuditDirectory {
    path: String,
    allocated: u64,
    logical: u64,
    files: u64,
    #[serde(default)]
    errors: u64,
}

#[derive(Deserialize)]
struct LegacyAudit {
    directories: Vec<AuditDirectory>,
    #[serde(default)]
    largest_files: Vec<(u64, u64, String)>,
    #[serde(default)]
    errors: Vec<(String, String)>,
}

/// Convert the pre-v1 directory summary without making it look like a complete scan.
pub fn import_audit(path: &Path) -> Result<Snapshot> {
    let audit = read_optional::<LegacyAudit>(path)?.context("The audit file does not exist")?;
    let captured = fs::metadata(path)
        .ok()
        .and_then(|entry| entry.modified().ok());
    let root = audit
        .directories
        .iter()
        .map(|entry| entry.path.as_str())
        .min_by_key(|entry| key(entry).len())
        .context("The audit contains no directory rows")?;
    ensure!(
        audit
            .directories
            .iter()
            .all(|entry| inside(&entry.path, root)),
        "The audit needs a recorded root containing every directory"
    );
    Ok(Snapshot {
        schema: 1,
        root: root.into(),
        folders: audit
            .directories
            .into_iter()
            .map(|entry| crate::Folder {
                path: entry.path,
                allocated: entry.allocated,
                logical: entry.logical,
                files: entry.files,
                errors: entry.errors,
            })
            .collect(),
        large_files: audit
            .largest_files
            .into_iter()
            .map(|(allocated, logical, path)| crate::KnownFile {
                path,
                allocated,
                logical,
                allocation_known: true,
            })
            .collect(),
        errors: audit
            .errors
            .into_iter()
            .map(|(path, reason)| format!("{path}: {reason}"))
            .collect(),
        source: "Imported audit · retained folders only".into(),
        captured_at_utc: captured.map(DateTime::from),
        verified_at_utc: None,
        verification_notice:
            "Imported audit coverage requires a full baseline before journal verification.".into(),
        ..Snapshot::default()
    })
}

pub fn export_snapshot(path: &Path, snapshot: &Snapshot) -> Result<()> {
    let temp = stage_snapshot(path, snapshot)?;
    temp.persist_noclobber(path)
        .context("Choose an unused destination for the snapshot")?;
    Ok(())
}

fn stage_snapshot(path: &Path, snapshot: &Snapshot) -> Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    if path.extension().is_some_and(|extension| extension == "gz") {
        let mut writer = GzEncoder::new(BufWriter::new(temp.as_file_mut()), Compression::fast());
        serde_json::to_writer(&mut writer, snapshot)?;
        writer.finish()?.flush()?;
    } else {
        let mut writer = BufWriter::new(temp.as_file_mut());
        serde_json::to_writer(&mut writer, snapshot)?;
        writer.flush()?;
    }
    temp.as_file().sync_all()?;
    Ok(temp)
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum FileOpener {
    #[default]
    FilePilot,
    Explorer,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Settings {
    pub default_opener: FileOpener,
    pub file_pilot_path: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_opener: FileOpener::default(),
            file_pilot_path: env::var_os("LOCALAPPDATA")
                .map(|base| PathBuf::from(base).join("Voidstar/FilePilot/FPilot.exe"))
                .unwrap_or_default(),
        }
    }
}

impl Settings {
    fn validate(&self) -> Result<()> {
        if self.default_opener == FileOpener::FilePilot && cfg!(windows) {
            ensure!(
                self.file_pilot_path.is_absolute()
                    && self
                        .file_pilot_path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case("FPilot.exe")),
                "Select the installed FPilot.exe"
            );
        }
        Ok(())
    }

    pub fn open_folder(&self, path: &str, directory: bool, force_explorer: bool) -> Result<()> {
        let path = Path::new(path);
        let target = if directory {
            path
        } else {
            path.parent()
                .context("This item has no containing folder")?
        };
        ensure!(
            target.is_absolute(),
            "The folder path is not absolute on this system"
        );
        #[cfg(windows)]
        let command = if !force_explorer && self.default_opener == FileOpener::FilePilot {
            self.validate()?;
            if self.file_pilot_path.is_file() {
                self.file_pilot_path.as_os_str()
            } else {
                std::ffi::OsStr::new("explorer.exe")
            }
        } else {
            std::ffi::OsStr::new("explorer.exe")
        };
        #[cfg(not(windows))]
        let command = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = force_explorer;
        std::process::Command::new(command)
            .arg(target)
            .spawn()
            .context("Open the folder")?;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct ReviewedCandidate {
    pub path: String,
    pub title: String,
    pub bytes: u64,
    pub kind: String,
    pub evidence: String,
    pub caution: String,
    pub reviewed_at_utc: Option<DateTime<Utc>>,
    pub measured_at_utc: Option<DateTime<Utc>>,
    pub newest_utc: Option<DateTime<Utc>>,
    #[serde(default = "enabled")]
    pub generated_area: bool,
    pub decision: String,
    pub contents: Vec<String>,
    pub why_large: String,
    pub recommended_action: String,
    pub recreate: String,
    pub preserve: Vec<String>,
    pub confidence: String,
}

fn enabled() -> bool {
    true
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub review: ReviewedCandidate,
    pub bytes: u64,
    pub measured: Option<DateTime<Utc>>,
    pub from_snapshot: bool,
    pub present_in_snapshot: bool,
}

pub fn reviewed_candidates(index: &Index, reviews: &[ReviewedCandidate]) -> Vec<Candidate> {
    let mut list = Vec::new();
    for review in reviews {
        if review.bytes == 0
            || review.reviewed_at_utc.is_none()
            || [&review.title, &review.evidence, &review.caution]
                .into_iter()
                .any(|value| value.trim().is_empty())
            || !inside(&review.path, &index.snapshot.root)
        {
            continue;
        }
        let recorded = index
            .row(&review.path)
            .map(|i| index.snapshot.folders[i].allocated)
            .or_else(|| {
                index
                    .file(&review.path)
                    .filter(|file| file.allocation_known)
                    .map(|file| file.allocated)
            });
        let measured = review.measured_at_utc.or(review.reviewed_at_utc);
        let verified = index.snapshot.verified_at_utc;
        let newer = verified.is_some_and(|at| measured.is_some_and(|m| at >= m));
        if recorded.is_none() && index.snapshot.complete && newer {
            continue;
        }
        let from_snapshot = newer && recorded.is_some();
        let bytes = if from_snapshot {
            recorded.unwrap_or_default()
        } else {
            review.bytes
        };
        if bytes != 0 {
            list.push(Candidate {
                review: review.clone(),
                bytes,
                from_snapshot,
                present_in_snapshot: recorded.is_some(),
                measured: if from_snapshot { verified } else { measured },
            });
        }
    }
    list.sort_by_key(|row| std::cmp::Reverse(row.bytes));
    list
}

pub fn inside(path: &str, root: &str) -> bool {
    let path = key(path);
    let root = key(root);
    let separator = if crate::windows_path(&root) {
        '\\'
    } else {
        '/'
    };
    path == root
        || path
            .strip_prefix(root.trim_end_matches(separator))
            .is_some_and(|rest| rest.starts_with(separator))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct AppRecord {
    pub display_name: String,
    pub version: String,
    pub publisher: String,
    pub install_path: String,
    pub measured_bytes: Option<u64>,
    pub reported_bytes: Option<u64>,
    pub measurement_scope: String,
    pub registration_state: String,
    pub confidence: String,
    pub notes: String,
    pub evidence: String,
    pub reviewed_at_utc: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct FolderDetail {
    pub folder_path: String,
    pub measured_at_utc: Option<DateTime<Utc>>,
    pub evidence: String,
    pub complete_immediate_children: bool,
    pub child_folders: Vec<DetailItem>,
    pub large_files: Vec<DetailItem>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct DetailItem {
    pub path: String,
    pub allocated: u64,
    pub logical: u64,
    #[serde(default = "enabled")]
    pub allocation_known: bool,
    pub evidence: String,
    pub recommendation: String,
    pub caution: String,
}

pub fn report(index: &Index, reviews: &[ReviewedCandidate], details: &[FolderDetail]) -> String {
    use std::fmt::Write;
    let root = &index.snapshot.root;
    let mut text = format!("# Disk Atlas storage report\n\nScope: {root}\n\n");
    let snapshot = &index.snapshot;
    if let Some(at) = snapshot.captured_at_utc {
        let _ = writeln!(text, "Captured: {at}");
    }
    if let Some(at) = snapshot.verified_at_utc {
        let _ = writeln!(text, "Verified through: {at}");
    }
    if !snapshot.verification_notice.is_empty() {
        let _ = writeln!(text, "{}", snapshot.verification_notice);
    }
    let _ = writeln!(text, "Source: {}", snapshot.source);
    let _ = writeln!(
        text,
        "Saved folders: {}\nRecorded coverage notices: {}\n",
        snapshot.folders.len(),
        snapshot.errors.len()
    );
    let _ = writeln!(text, "## Largest measured entries\n");
    let row = index.row(root).expect("validated snapshot");
    for entry in crate::review::entries(index, row).into_iter().take(32) {
        let footprint = entry.allocated.map_or_else(
            || "Unknown allocation".to_owned(),
            |n| format!("{n} allocated bytes"),
        );
        let _ = writeln!(
            text,
            "- {} · {} · {}",
            entry.path,
            footprint,
            entry.role.label()
        );
    }
    let _ = writeln!(text, "\n## Reviewed candidates\n");
    for item in reviewed_candidates(index, reviews) {
        let entry = item.review;
        let _ = writeln!(
            text,
            "### {}\n\n{}\n\n{} allocated bytes · {}\n",
            entry.title, entry.path, item.bytes, entry.kind
        );
        if let Some(date) = item.measured {
            let _ = writeln!(text, "Measured: {date}");
        }
        if let Some(date) = entry.reviewed_at_utc {
            let _ = writeln!(text, "Purpose reviewed: {date}");
        }
        if !item.present_in_snapshot {
            let _ = writeln!(text, "The current index does not contain this path.");
        }
        for (heading, value) in [
            ("Decision", entry.decision),
            ("Contents", entry.contents.join("; ")),
            ("Why it is large", entry.why_large),
            ("Recommended action", entry.recommended_action),
            ("Caution", entry.caution),
            ("Preserve", entry.preserve.join("; ")),
            ("Can it be recreated", entry.recreate),
            ("Confidence", entry.confidence),
            ("Evidence", entry.evidence),
        ] {
            if !value.trim().is_empty() {
                let _ = writeln!(text, "- {heading}: {value}");
            }
        }
        text.push('\n');
    }
    if !details.is_empty() {
        let _ = writeln!(text, "## Local folder evidence\n");
    }
    for detail in details.iter().filter(|d| inside(&d.folder_path, root)) {
        let _ = writeln!(text, "### {}\n\n{}\n", detail.folder_path, detail.evidence);
        if let Some(date) = detail.measured_at_utc {
            let _ = writeln!(text, "Measured: {date}\n");
        }
        if snapshot.complete
            && snapshot
                .verified_at_utc
                .is_some_and(|at| detail.measured_at_utc.is_none_or(|measured| measured < at))
        {
            let _ = writeln!(
                text,
                "This imported evidence predates the current complete index.\n"
            );
        }
        for item in detail
            .child_folders
            .iter()
            .chain(&detail.large_files)
            .take(16)
        {
            let amount = if item.allocation_known {
                format!("{} allocated bytes", item.allocated)
            } else {
                format!("Unknown allocation · {} logical bytes", item.logical)
            };
            let _ = writeln!(
                text,
                "- {} · {} · {} {} {}",
                item.path, amount, item.evidence, item.recommendation, item.caution
            );
        }
        text.push('\n');
    }
    text
}

pub fn save_report(path: &Path, text: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(text.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)
        .context("Choose an unused destination for this report")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Folder;
    use serde_json::json;

    #[test]
    fn imports_legacy_audit_without_marking_it_verified() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("audit.json");
        write_json(
            &input,
            &json!({
                "directories": [
                    {"path": "S:\\Media", "allocated": 35, "logical": 40, "files": 1},
                    {"path": "S:\\", "allocated": 60, "logical": 68, "files": 3}
                ],
                "largest_files": [[30, 40, "S:\\Media\\example.bin"]],
                "errors": [["S:\\Private", "Access denied"]]
            }),
        )?;
        let snapshot = import_audit(&input)?;
        assert!(!snapshot.complete);
        assert!(snapshot.verified_at_utc.is_none());
        let index = Index::new(snapshot)?;
        assert_eq!(index.snapshot.root, r"S:\");
        assert_eq!(index.file(r"S:\Media\example.bin").unwrap().allocated, 30);
        assert_eq!(index.snapshot.errors.len(), 1);
        Ok(())
    }

    #[test]
    fn opens_existing_workspace_and_preserves_index_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ws = Workspace::new(dir.path().into())?;
        let snapshot = Snapshot {
            schema: 1,
            root: r"S:\".into(),
            complete: true,
            verified_at_utc: Some("2026-11-22T06:15:00Z".parse()?),
            folders: vec![
                Folder {
                    path: r"S:\".into(),
                    allocated: 540,
                    ..Default::default()
                },
                Folder {
                    path: r"S:\Media".into(),
                    allocated: 50,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        export_snapshot(&ws.snapshot_path(), &snapshot)?;
        let original = fs::read(ws.snapshot_path())?;
        let reviews = json!([
            {"Title":"Media reviewed", "Path":"s:\\media", "Bytes":120, "Evidence":"Reviewed local fixture",
                "Caution":"Keep originals","ReviewedAtUtc":"2026-11-28T11:00:00+01:00","MeasuredAtUtc":"2026-11-21T09:00:00Z"},
            {"Title":"Old cache", "Path":"S:\\Gone", "Bytes":120, "Evidence":"Reviewed local fixture",
                "Caution":"Keep originals","ReviewedAtUtc":"2026-11-21T09:00:00Z"}
        ]);
        write_json(&dir.path().join("review-candidates.json"), &reviews)?;
        write_json(
            &dir.path().join("app-inventory.json"),
            &json!([
                {"DisplayName":"Example Editor", "MeasuredBytes":55,"ReportedBytes":123}
            ]),
        )?;
        write_json(
            &dir.path().join("folder-details.json"),
            &json!([
                {"FolderPath":"S:\\Media","LargeFiles":[{"Path":"S:\\Media\\sample.bin","Logical":99,"AllocationKnown":false}]}
            ]),
        )?;
        let details = dir.path().join("folder-details.json");
        let content = fs::read(&details)?;
        let mut bom = b"\xEF\xBB\xBF".to_vec();
        bom.extend(content);
        fs::write(details, bom)?;
        let setting = Settings {
            default_opener: FileOpener::Explorer,
            file_pilot_path: PathBuf::new(),
        };
        ws.save_settings(&setting)?;
        let index = ws.open_index()?.context("Fixture index absent")?;
        let results = reviewed_candidates(&index, &ws.reviews()?);
        assert_eq!(results.len(), 1);
        assert!(results[0].from_snapshot);
        assert_eq!(results[0].bytes, 50);
        assert_eq!(ws.apps()?[0].measured_bytes, Some(55));
        assert!(!ws.details()?[0].large_files[0].allocation_known);
        assert_eq!(ws.settings()?.default_opener, FileOpener::Explorer);
        assert_eq!(fs::read(ws.snapshot_path())?, original);
        assert!(export_snapshot(&ws.snapshot_path(), &snapshot).is_err());
        assert_eq!(fs::read(ws.snapshot_path())?, original);
        Ok(())
    }
}
