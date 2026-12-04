use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
#[cfg(feature = "desktop")]
use disk_atlas::desktop;
use disk_atlas::{Index, history, manifest, review, scan, workspace::Workspace};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
fn main() -> Result<()> {
    let raw: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(windows)]
    if let Some(command) = raw
        .first()
        .filter(|cmd| cmd.to_string_lossy().starts_with("--history-") || *cmd == "--collector")
        && disk_atlas::history_windows::dispatch(command, &raw[1..], &Workspace::local()?, None)?
    {
        return Ok(());
    }
    let mut args = raw.into_iter();
    match args.next() {
        #[cfg(feature = "desktop")]
        None => desktop::open()?,
        #[cfg(not(feature = "desktop"))]
        None => {
            bail!("Use --help for headless commands or rebuild with the default desktop feature")
        }
        #[cfg(feature = "desktop")]
        Some(command) if command == "--history" => {
            desktop::open_workbench(Workspace::local()?, false, true)?;
        }
        #[cfg(feature = "desktop")]
        Some(command) if command == "--review" => {
            let workspace = if let Some(option) = args.next() {
                if option != "--review-data" {
                    bail!("Use --review --review-data DIRECTORY");
                }
                Workspace::new(PathBuf::from(
                    args.next().context("Enter an absolute fixture directory")?,
                ))?
            } else {
                Workspace::local()?
            };
            desktop::open_workbench(workspace, true, false)?;
        }
        Some(command) if command == "import-audit" => {
            let source = PathBuf::from(args.next().context("Provide a legacy audit JSON file")?);
            let destination = PathBuf::from(
                args.next()
                    .context("Provide a new .json or .json.gz path")?,
            );
            let snapshot = disk_atlas::workspace::import_audit(&source)?;
            disk_atlas::workspace::export_snapshot(&destination, &snapshot)?;
        }
        Some(command) if command == "report" => {
            let workspace = Workspace::local()?;
            let index = workspace
                .open_index()?
                .context("There is no saved snapshot in the workspace")?;
            let report =
                disk_atlas::workspace::report(&index, &workspace.reviews()?, &workspace.details()?);
            if let Some(path) = args.next() {
                disk_atlas::workspace::save_report(&PathBuf::from(path), &report)?;
            } else {
                print!("{report}");
            }
        }
        Some(command) if command == "workspace-summary" => {
            let workspace = match args.next() {
                Some(path) => Workspace::new(PathBuf::from(path))?,
                None => Workspace::local()?,
            };
            let saved = workspace.open_index()?;
            let reviews = workspace.reviews()?;
            let settings = workspace.settings()?;
            let now = Utc::now();
            let last_day = history::read(
                &workspace.history_path(),
                now - Duration::days(1),
                now,
                &AtomicBool::new(false),
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "saved_folders": saved.as_ref().map(|index| index.snapshot.folders.len()),
                    "saved_verification_at": saved.as_ref().and_then(|index| index.snapshot.verified_at_utc),
                    "saved_large_files": saved.as_ref().map(|index| index.snapshot.large_files.len()),
                    "reviewed_candidates": reviews.len(),
                    "reviewed_candidates_in_scope": saved.as_ref().map(|index| disk_atlas::workspace::reviewed_candidates(index, &reviews).len()),
                    "app_inventory": workspace.apps()?.len(),
                    "folder_evidence": workspace.details()?.len(),
                    "opener": settings.default_opener,
                    "last_day": { "samples":last_day.sample_count, "folder_measurements":last_day.folder_measurements,
                        "incomplete_lines":last_day.incomplete_lines, "limited":last_day.limited },
                }))?
            );
        }
        Some(command) if command == "history" => {
            let now = Utc::now();
            let date = |arg: std::ffi::OsString| -> Result<DateTime<Utc>> {
                arg.to_str()
                    .context("Enter a UTC timestamp, for example 2026-11-10T00:00:00Z")?
                    .parse()
                    .context("Parse UTC timestamp")
            };
            let from = args
                .next()
                .map(date)
                .transpose()?
                .unwrap_or(now - Duration::days(1));
            let to = args.next().map(date).transpose()?.unwrap_or(now);
            let workspace = Workspace::local()?;
            let data = history::read(&workspace.history_path(), from, to, &AtomicBool::new(false))?;
            println!("{}", serde_json::to_string(&data)?);
        }
        Some(command) if command == "scan" => {
            let path = PathBuf::from(args.next().context("Provide a folder to scan")?);
            println!("{}", serde_json::to_string(&scan(&path)?)?);
        }
        Some(command) if command == "manifest" => {
            let root = PathBuf::from(args.next().context("Provide a folder to snapshot")?);
            let mut output = None;
            let mut hash = false;
            while let Some(flag) = args.next() {
                if flag == "-o" && output.is_none() {
                    output = Some(PathBuf::from(
                        args.next()
                            .context("Provide a new manifest path after -o")?,
                    ));
                } else if flag == "--sha256" && !hash {
                    hash = true;
                } else {
                    bail!("Use manifest DIRECTORY [-o NEW.json] [--sha256]");
                }
            }
            let data = manifest::capture(&root, hash)?;
            if let Some(output) = output {
                manifest::save(&output, &data)?;
                println!(
                    "{}",
                    json!({"schema_version": 1, "manifest": output, "sha256": hash})
                );
            } else {
                println!("{}", serde_json::to_string(&data)?);
            }
        }
        Some(command) if command == "compare" => {
            let before = PathBuf::from(args.next().context("Provide a baseline manifest")?);
            let after = PathBuf::from(args.next().context("Provide a folder or later manifest")?);
            let output = match args.next() {
                None => None,
                Some(flag) if flag == "-o" => Some(PathBuf::from(
                    args.next().context("Provide a new report path after -o")?,
                )),
                _ => bail!("Use compare BASELINE.json DIRECTORY|LATER.json [-o NEW.json]"),
            };
            if args.next().is_some() {
                bail!("Use compare BASELINE.json DIRECTORY|LATER.json [-o NEW.json]");
            }
            let before = manifest::load(&before)?;
            let after = if fs_is_directory(&after)? {
                manifest::capture(&after, before.sha256)?
            } else {
                manifest::load(&after)?
            };
            let report = manifest::compare(&before, &after);
            if let Some(output) = output {
                manifest::save(&output, &report)?;
                println!(
                    "{}",
                    json!({"schema_version": 1, "report": output, "counts": report.counts()})
                );
            } else {
                println!("{}", serde_json::to_string(&report)?);
            }
        }
        Some(command) if command == "inspect" => {
            let path = PathBuf::from(args.next().context("Provide a saved snapshot")?);
            let index = Index::open(&path)?;
            let root = index.row(&index.snapshot.root).unwrap();
            println!(
                "{}",
                serde_json::to_string(
                    &json!({"root": &index.snapshot.folders[root], "children": index.children(root).iter().map(|i|&index.snapshot.folders[*i]).collect::<Vec<_>>(), "coverage_messages":index.snapshot.errors.len()})
                )?
            );
        }
        Some(command) if command == "review" => {
            let path = PathBuf::from(args.next().context("Provide a saved snapshot")?);
            let index = Index::open(&path)?;
            let root = index.row(&index.snapshot.root).unwrap();
            let current = if let Some(folder) = args.next() {
                index
                    .row(&folder.to_string_lossy())
                    .context("Folder is absent from the snapshot")?
            } else {
                root
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema_version": 1,
                    "root": index.snapshot.root,
                    "source": index.snapshot.source,
                    "complete": index.snapshot.complete,
                    "scope": review::folder(&index, current),
                    "entries": review::entries(&index, current),
                    "notes": [
                        "Review children by measured footprint. Review categories describe what to inspect.",
                        "Saved coverage, hardlinks, and changes during collection can affect the totals."
                    ]
                }))?
            );
        }
        #[cfg(feature = "desktop")]
        Some(command) if command == "--render-review" => {
            let path = PathBuf::from(args.next().context("Provide a destination PNG")?);
            let view = args.next().and_then(|value| value.into_string().ok());
            desktop::capture(path, view.as_deref().unwrap_or("map"))?;
        }
        Some(command) if command == "--help" => println!(
            "Disk Atlas\n  disk-atlas                 Open desktop\n  disk-atlas scan DIRECTORY  Read-only scan as JSON\n  disk-atlas manifest DIRECTORY [-o NEW.json] [--sha256]\n  disk-atlas compare BASELINE.json DIRECTORY|LATER.json [-o NEW.json]\n  disk-atlas inspect SNAPSHOT.json.gz\n  disk-atlas review SNAPSHOT.json.gz [FOLDER]\n  disk-atlas report [OUTPUT.txt]\n  disk-atlas import-audit SOURCE.json DESTINATION.json.gz\n  disk-atlas workspace-summary [DIRECTORY]\n  disk-atlas history [FROM_UTC] [TO_UTC]"
        ),
        _ => bail!("Use disk-atlas --help for supported commands"),
    }
    Ok(())
}

fn fs_is_directory(path: &std::path::Path) -> Result<bool> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        return Ok(true);
    }
    if metadata.file_type().is_symlink() {
        bail!("Choose a plain local manifest file or directory");
    }
    Ok(false)
}
