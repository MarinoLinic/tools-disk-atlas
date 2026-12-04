use crate::{Folder, Snapshot, key, scan_with_cancel, workspace::inside};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Checkpoint {
    pub journal_id: u64,
    pub next_usn: i64,
    pub captured_at_utc: Option<DateTime<Utc>>,
}

/// An absent child removes its prior contribution. Permission errors must
/// never be supplied as absence. The caller stages the resulting index.
pub fn merge(snapshot: &mut Snapshot, scope: &str, fresh: Option<Snapshot>) -> Result<()> {
    ensure!(
        inside(scope, &snapshot.root),
        "The refreshed folder is outside the saved root"
    );
    if key(scope) == key(&snapshot.root) {
        let mut fresh =
            fresh.context("The saved root is unavailable; keep the previous snapshot")?;
        ensure!(
            key(&fresh.root) == key(scope),
            "The replacement root changed while scanning"
        );
        fresh.history = std::mem::take(&mut snapshot.history);
        *snapshot = fresh;
        return Ok(());
    }
    let scope_key = key(scope);
    let old = snapshot
        .folders
        .iter()
        .find(|row| key(&row.path) == scope_key)
        .context("The refreshed folder is not in the saved index")?;
    let previous = counts(old);
    let next = if let Some(fresh) = &fresh {
        ensure!(
            key(&fresh.root) == scope_key,
            "The replacement folder changed while scanning"
        );
        fresh
            .folders
            .iter()
            .find(|row| key(&row.path) == scope_key)
            .map(counts)
            .context("The refresh result is missing its root totals")?
    } else {
        [0; 4]
    };
    snapshot
        .folders
        .retain(|folder| !inside(&folder.path, scope));
    snapshot
        .large_files
        .retain(|file| !inside(&file.path, scope));
    snapshot.errors.retain(|message| {
        message
            .split_once(": ")
            .is_none_or(|(path, _)| !inside(path, scope))
    });
    for folder in snapshot
        .folders
        .iter_mut()
        .filter(|folder| inside(scope, &folder.path))
    {
        let total = counts(folder);
        let adjust = |i: usize| total[i].saturating_sub(previous[i]).saturating_add(next[i]);
        folder.allocated = adjust(0);
        folder.logical = adjust(1);
        folder.files = adjust(2);
        folder.errors = adjust(3);
    }
    if let Some(fresh) = fresh {
        snapshot.folders.extend(fresh.folders);
        snapshot.large_files.extend(fresh.large_files);
        snapshot.errors.extend(fresh.errors);
        snapshot.errors.truncate(1500);
    }
    Ok(())
}

fn counts(row: &Folder) -> [u64; 4] {
    [row.allocated, row.logical, row.files, row.errors]
}

pub fn measure(path: &Path, cancel: &AtomicBool) -> Result<Snapshot> {
    #[cfg(windows)]
    let started = crate::journal::capture(path);
    let baseline = scan_with_cancel(path, cancel)?;
    #[cfg(windows)]
    let baseline = {
        let mut baseline = baseline;
        baseline.access_mode = crate::journal::access_mode()
            .unwrap_or("Unknown")
            .to_owned();
        baseline.verified_at_utc = None;
        match started {
            Ok(checkpoint) => {
                baseline.journal = Some(checkpoint);
                let refreshed =
                    crate::journal::changes(path, baseline.journal.as_ref().unwrap(), cancel)
                        .and_then(|changes| {
                            ensure!(
                                changes.folders.is_empty(),
                                "Files changed in the scan root during capture"
                            );
                            Ok(changes.checkpoint)
                        });
                match refreshed {
                    Ok(checkpoint) => {
                        baseline.verified_at_utc = checkpoint.captured_at_utc;
                        baseline.journal = Some(checkpoint);
                    }
                    Err(error) => {
                        baseline.verification_notice =
                            format!("Saved capture; NTFS verification still needed ({error:#}).");
                    }
                }
            }
            Err(error) => {
                baseline.verification_notice =
                    format!("Saved capture; NTFS verification unavailable ({error:#}).");
            }
        }
        baseline
    };
    ensure!(!cancel.load(Ordering::Relaxed), "Scan canceled");
    Ok(baseline)
}

#[cfg(windows)]
pub fn refresh(snapshot: &mut Snapshot, cancel: &AtomicBool) -> Result<()> {
    ensure!(
        snapshot.complete,
        "A partial or imported index needs a full baseline first"
    );
    ensure!(
        snapshot.access_mode == crate::journal::access_mode()?,
        "Windows access mode changed. Run a full scan for this access mode"
    );
    let checkpoint = snapshot
        .journal
        .as_ref()
        .context("The saved index has no NTFS checkpoint. Run a full scan")?;
    let changes = crate::journal::changes(Path::new(&snapshot.root), checkpoint, cancel)?;
    if !changes.folders.is_empty() {
        let mut affected = Vec::<String>::new();
        {
            let indexed: std::collections::HashMap<_, _> = snapshot
                .folders
                .iter()
                .map(|folder| (key(&folder.path), folder.path.as_str()))
                .collect();
            for folder in changes.folders {
                let mut current = Some(folder.as_str());
                while let Some(path) = current {
                    if let Some(known) = indexed.get(&key(path)) {
                        affected.push((*known).to_owned());
                        break;
                    }
                    current = Path::new(path).parent().and_then(|parent| parent.to_str());
                }
            }
        }
        affected.sort_by_key(|path| path.len());
        let mut scopes: Vec<String> = Vec::new();
        for folder in affected {
            ensure!(
                key(&folder) != key(&snapshot.root),
                "A change reached the whole scan root. Verify with a new full scan"
            );
            if !scopes.iter().any(|parent| inside(&folder, parent)) {
                scopes.push(folder);
            }
        }
        for scope in scopes {
            ensure!(!cancel.load(Ordering::Relaxed), "Verification canceled");
            let path = Path::new(&scope);
            let result = match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.is_dir() && !crate::skip(&meta) => Some(
                    scan_with_cancel(path, cancel).with_context(|| format!("Refresh {scope}"))?,
                ),
                Ok(_) => anyhow::bail!(
                    "A verified folder is inaccessible or changed type; run a full scan"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("Inspect {scope}")),
            };
            merge(snapshot, &scope, result)?;
        }
    }
    ensure!(!cancel.load(Ordering::Relaxed), "Verification canceled");
    snapshot.verified_at_utc = changes.checkpoint.captured_at_utc;
    snapshot.journal = Some(changes.checkpoint);
    snapshot.verification_notice.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_reconciles_indexed_child_totals_without_losing_siblings() -> Result<()> {
        let row = |path: &str, allocated| Folder {
            path: path.into(),
            allocated,
            logical: allocated,
            files: allocated,
            errors: 0,
        };
        let mut baseline = Snapshot {
            schema: 1,
            root: r"S:\".into(),
            folders: vec![
                row(r"S:\", 80),
                row(r"S:\A", 40),
                row(r"S:\A\Keep", 20),
                row(r"S:\A\Change", 20),
                row(r"S:\B", 40),
            ],
            ..Default::default()
        };
        let changed = Snapshot {
            root: r"S:\A\Change".into(),
            folders: vec![row(r"S:\A\Change", 27), row(r"S:\A\Change\New", 17)],
            ..Default::default()
        };
        merge(&mut baseline, r"s:\a\change", Some(changed))?;
        assert_eq!(baseline.folders[0].allocated, 87);
        assert_eq!(baseline.folders[1].allocated, 47);
        assert_eq!(baseline.folders[2].allocated, 20);
        merge(&mut baseline, r"S:\A\Change", None)?;
        assert_eq!(baseline.folders[0].allocated, 60);
        assert_eq!(baseline.folders[1].allocated, 20);
        assert!(baseline.folders.iter().all(|p| !p.path.contains("Change")));
        assert!(merge(&mut baseline, r"S:\", None).is_err());
        Ok(())
    }
}
