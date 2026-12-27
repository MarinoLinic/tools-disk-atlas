# Disk Atlas

<img src="favicon.svg" width="48" height="48" alt="" />

Disk Atlas maps allocated storage and keeps the evidence needed to review it. Browse a saved drive, check large folders and applications, and see when space changed. It reads file metadata and leaves file and application cleanup to you.

![Disk Atlas space map with protected system storage selected](docs/screenshots/rust-space-map.png)

## Run from source

Install [Rust](https://rustup.rs/), then run the desktop app explicitly from this checkout.

```text
cargo run --locked --release
```

On Windows, install the desktop and command-line binaries once. The **Disk Atlas** shortcut in the project folder and Start menu then opens the installed app directly.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\install-desktop.ps1
```

When replacing a previous Windows installation, close its reporting window and use the same command with **-MigrateExisting**. Setup first reads the existing workspace. It installs into the same application path, preserves the collector's active and startup preferences, and checks the collector handoff before retiring the previous runtime files and extra launcher. Use the single **Disk Atlas** shortcut afterward. Rebuilds are explicit setup operations.

The scanner, saved index, reviews, and Desktop run from source on Windows, macOS and Linux. Linux desktop development needs the system's GTK/OpenGL and X11/Wayland development packages. Windows provides background Space history capture, the NTFS journal, and Windows file-manager integration. Existing history captured on Windows can be read from an isolated workspace on other platforms.

## Browse and verify

- **Space map** shows up to four levels of the indexed folder hierarchy. When a tile has room, its children appear beneath its title. Select a tile to see its allocation and path, or double-click a folder tile to open it. Breadcrumbs and **Up** follow the indexed tree. **Back** visits the previous scope. **Ctrl+L** jumps to an exact saved folder.
- **Scope review** lists retained files and folders for the current scope. **Ctrl+F** focuses the current-folder filter. Turn on **Folder map** to compare the same filtered folders in the resizable inline map. **Keep / System** appears muted and stays readable. A measured file keeps its area in the map. An unknown allocation appears in the list and contributes zero fabricated area.
- **Large files** ranks retained files across the snapshot. Its inspector shows allocated and logical sizes separately and opens the containing folder. **Coverage** lists the exact recorded notices, source, and baseline access.
- **Cleanup review** reads exact, privately reviewed entries. Inspect scope, dates, purpose and what to preserve. **Apps** distinguishes measured installation folders from registry estimates. **Ctrl+F** focuses search in both views.
- **Space history** graphs free space and pagefile reservation. Drag across the chart to compare folder measurements in that interval. The table shows signed changes and coverage. Select a row to see measured before and after sizes, observation times, and recorded exclusions beside the table. On the installed Windows app, start or stop the sampler and choose whether it starts at sign-in. Visible rolling views of at least 30 days refresh every ten minutes. An open date editor or chart selection pauses refresh.
- **Open snapshot** inspects an exported schema-1 JSON or JSON Gzip file. **Scan folder** runs a read-only metadata scan on the selected folder. **Use as saved index** explicitly replaces the current workspace index and keeps one prior index as recovery. The **Export** menu saves a snapshot or storage report for the currently open index to a destination you select.
- **Verify saved index** needs a complete, compatible NTFS journal checkpoint. When the access mode or journal changes, a full baseline is required. The saved scan remains available with its original timestamp. Normal opening never silently starts a new full-drive scan. To create an administrator baseline, close the reporting window. Open Disk Atlas with Windows **Run as administrator**, select a scope, and choose **Use as saved index** when the read-only scan completes.

![Disk Atlas current-folder filter and optional inline map](docs/screenshots/rust-review.png)

![Disk Atlas large files with known and unknown allocation](docs/screenshots/large-files.png)

Allocated size describes space on disk. Logical size describes apparent file length. Shared links, skipped paths, sparse files and changes during scanning can make folder totals differ from the live volume total. Reparse and offline entries are skipped. They are never opened to hydrate cloud data. A folder name, old timestamp or absent process is insufficient evidence to remove its contents.

![Disk Atlas space history with a marked sampling gap](docs/screenshots/history.png)

## Command line

The headless build avoids the desktop dependencies. Use **disk-atlas-cli.exe** from the Windows installation, or prefix the following commands with **cargo run --locked --release --no-default-features --**.

```text
--help
workspace-summary
inspect example.json.gz
review example.json.gz
history 2026-11-10T00:00:00Z 2026-11-11T00:00:00Z
scan example-directory
manifest example-directory --sha256 -o baseline.json
compare baseline.json other-directory -o comparison.json
compare baseline.json later.json
report storage-review.txt
import-audit old-audit.json imported-snapshot.json.gz
```

**workspace-summary** returns counts and freshness. **inspect**, **review**, **history** and **scan** emit JSON. **report** uses the current saved index and includes reviewed purpose and preservation details. **import-audit** converts the older directory summary to a separate incomplete snapshot. Use new paths for exports.

**manifest** inventories a folder by case-sensitive relative path. Save the JSON outside that folder. Capture stops with an incomplete manifest error if a name cannot be represented in Unicode or two entries would share a key. The default uses metadata, including logical bytes, filesystem-reported allocated bytes when available, modification time and file identity. **--sha256** explicitly reads resident files for content verification. Both modes skip links, junctions, offline items and cloud reparse points, including any subtree they conceal.

**compare** accepts a baseline manifest and a folder or later manifest. A live folder inherits the baseline's hash mode. **-o** saves the full report to a new path and prints the counts. Without **-o**, the report goes to stdout. **verified_match** means the primary file data had matching SHA-256 digests. **metadata_match** means the size and modification time matched. **metadata_changed** flags a timestamp difference without resolving content.

File identity is independent of content. Use fresh captures on the same computer when checking for hardlinks. **shared_file_id** means the recorded IDs agree, and **different_file_ids** identifies separate file objects. Filesystems can reuse IDs after deletion. **skipped** includes unreadable entries and paths hidden behind excluded subtrees. Allocation is per file object and should be counted once per shared identity. The report gives point-in-time observations and preserves the sources. [Windows file identity documentation](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/ns-fileapi-by_handle_file_information#remarks)

Windows history controls also accept **--history-status**, **--history-start** and **--history-stop**. Use an isolated **DISK_ATLAS_DATA_DIR** during development. Source previews read an existing workspace with **--review --review-data DIRECTORY**, leaving its files untouched.

With collection stopped, **--history-seed SNAPSHOT** imports baseline folder measurements and adds saved samples only when there was no existing sample collection. If interrupted, retry with the same snapshot and scopes. Disk Atlas checks the pending import against the monthly files, appends missing records and marks completion in **seed.json** after verification.

## Local data and compatibility

The Windows workspace is under **%LOCALAPPDATA%\DiskAtlas**. Disk Atlas uses **~/Library/Application Support/DiskAtlas** on macOS and **$XDG_DATA_HOME/disk-atlas**, with **~/.local/share/disk-atlas** as a fallback, on Linux. Set **DISK_ATLAS_DATA_DIR** to an absolute path to override the default.

The Rust app reads the schema-1 **snapshot.json.gz**, **settings.json**, **review-candidates.json**, **app-inventory.json**, **folder-details.json** or **folder-details/**, and **history/** in place. File names, JSON field names, and monthly history paths remain compatible. Existing capture, measurement and review dates retain their meaning. A purpose review never makes an older measurement supersede a newer complete scan. The collector writes one append-only history stream and records interrupted coverage as a gap.

On Windows, choose File Pilot or Explorer in Settings. File Pilot receives a single folder argument and Explorer can open a folder directly. Runtime files live separately in **app/** under the workspace. Private indexes, settings, reports, screenshots and manifests belong outside the repository.

## Contributor checks

```text
cargo fmt --all --check
cargo check --locked --all-targets
cargo test --locked --lib
cargo test --locked --no-default-features --lib
```

Render the actual native UI with fictional data using **cargo run --locked --release -- --render-review PATH map**. Use **map-compact** and **history-compact** for the minimum window width, and **history-empty** for a range without measurements. Other scenarios are **inside**, **review**, **candidates**, **apps**, **history**, **settings**, **large-files**, **coverage**, **scope-search**, and **empty**. Use a new PNG path outside the checkout. The artwork and application source are available under the [MITNC-1.0](LICENSE).
