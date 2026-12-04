---
name: disk-atlas
description: Use Disk Atlas for saved storage evidence, folder manifests, copy verification, hardlink checks, and read-only cleanup review without recalling cloud placeholders.
---

# Disk Atlas

Capture a folder with `disk-atlas-cli.exe manifest DIRECTORY -o NEW.json` and run `disk-atlas-cli.exe compare BASELINE.json DIRECTORY_OR_MANIFEST -o REPORT.json`. Use `--sha256` explicitly when verifying resident file contents. Distinguish metadata matches, verified hashes, shared file IDs, and skipped entries. Interpret file IDs on the same computer and save reports outside the compared folders.

Read the checkout's README.md and AGENTS.md. Open **Disk Atlas** from the installed project shortcut or Start menu. Run **install-desktop.ps1** explicitly to build and install updates. Use **--review --review-data DIRECTORY** to validate an isolated snapshot without changing it.

Use **disk-atlas-cli.exe workspace-summary** for a machine-readable overview. **review SNAPSHOT [FOLDER]** returns coverage and measured entries. **report OUTPUT** exports a private assessment. **history** reads the existing monthly observations, while **--history-status** checks the Windows sampler without starting or stopping it.

Prefer saved evidence and targeted metadata scans before a whole drive scan. Private Windows data lives in **%LOCALAPPDATA%\DiskAtlas**. Check dates, capture scope, access coverage and retention before calling a result current. Distinguish logical bytes, allocated bytes, current volume free space and pagefile reservation. Scans must skip cloud hydration. Preserve original files, projects and recordings. Names and dates only guide inspection. Any separately authorized cleanup follows the user's Windows Recycle Bin policy.
