param(
    [switch]$SkipBuild,
    [switch]$MigrateExisting,
    [switch]$NoShortcuts,
    [switch]$KeepPreviousRuntime
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'This installer runs on Windows.' }
$local = [IO.Path]::GetFullPath($env:LOCALAPPDATA)
$data = Join-Path $local 'DiskAtlas'
$installed = Join-Path $data 'app'
$desktopExe = Join-Path $installed 'DiskAtlas.exe'
$cliExe = Join-Path $installed 'disk-atlas-cli.exe'
$previousTarget = $env:CARGO_TARGET_DIR
$previousPath = $env:PATH
$previousData = $env:DISK_ATLAS_DATA_DIR
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$runName = 'Disk Atlas Collector'

Push-Location -LiteralPath $PSScriptRoot
try {
    $target = if ($previousTarget) { [IO.Path]::GetFullPath($previousTarget) } else {
        Join-Path $data 'cargo-target'
    }
    if (-not $SkipBuild) {
        $command = Get-Command cargo.exe -ErrorAction SilentlyContinue
        $cargo = if ($command) { $command.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
        if (-not (Test-Path -LiteralPath $cargo -PathType Leaf)) { throw 'Install Rust with rustup and rerun setup.' }
        $env:CARGO_TARGET_DIR = $target
        $mingw = Join-Path $env:SystemDrive 'msys64\mingw64\bin'
        if (-not (Get-Command gcc.exe -ErrorAction SilentlyContinue) -and
            (Test-Path -LiteralPath (Join-Path $mingw 'gcc.exe') -PathType Leaf)) {
            $env:PATH = "$mingw;$env:PATH"
        }
        & $cargo build --locked --release --bin disk-atlas-desktop --bin disk-atlas
        if ($LASTEXITCODE) { throw 'Build failed. The installed app and its data were preserved.' }
    }
} finally {
    $env:PATH = $previousPath
    $env:CARGO_TARGET_DIR = $previousTarget
    Pop-Location
}

$sourceDesktop = Join-Path $target 'release\disk-atlas-desktop.exe'
$sourceCli = Join-Path $target 'release\disk-atlas.exe'
foreach ($path in @($sourceDesktop, $sourceCli)) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw 'Run setup without -SkipBuild to build both Disk Atlas binaries.' }
}
$legacyFiles = @('DiskAtlas.dll', 'DiskAtlas.deps.json', 'DiskAtlas.runtimeconfig.json')
$legacy = Test-Path -LiteralPath (Join-Path $installed 'DiskAtlas.dll') -PathType Leaf
if ($legacy -and -not $MigrateExisting) {
    throw 'The former Disk Atlas is installed. Use -MigrateExisting for the verified one-time cutover.'
}
if (Test-Path -LiteralPath $installed) {
    $info = Get-Item -LiteralPath $installed
    if ($info.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'The installation folder must be a local directory.' }
}
$existing = Get-Process -Name DiskAtlas -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $desktopExe -and $_.MainWindowHandle -ne 0 }
if ($existing) { throw 'Close the Disk Atlas reporting window before updating its executable.' }

function Take-State {
    $json = & $sourceCli --history-status
    if ($LASTEXITCODE) { throw 'Could not check Disk Atlas history status.' }
    $json | ConvertFrom-Json
}

function Publish-Binary([string]$source, [string]$destination, [string]$rollback) {
    $stage = "$destination.$([guid]::NewGuid().ToString('N')).pending"
    Copy-Item -LiteralPath $source -Destination $stage
    if (Test-Path -LiteralPath $destination -PathType Leaf) {
        [IO.File]::Replace($stage, $destination, $rollback)
    } else {
        [IO.File]::Move($stage, $destination)
    }
}

function Wait-Collector([bool]$running) {
    for ($attempt = 0; $attempt -lt 100; $attempt++) {
        if ((Take-State).running -eq $running) { return }
        Start-Sleep -Milliseconds 100
    }
    throw 'The Disk Atlas collector did not finish changing state.'
}

function Recycle-File([string]$name) {
    if (Test-Path -LiteralPath $name -PathType Leaf) {
        Add-Type -AssemblyName Microsoft.VisualBasic
        [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($name, 'OnlyErrorDialogs', 'SendToRecycleBin')
    }
}

$env:DISK_ATLAS_DATA_DIR = $data
$before = $null
$rollbackExe = Join-Path $installed ('DiskAtlas-rollback-' + [guid]::NewGuid().ToString('N') + '.exe')
$rollbackCli = Join-Path $installed ('DiskAtlas-cli-rollback-' + [guid]::NewGuid().ToString('N') + '.exe')
$published = $false
$restarted = $false
$register = $false
try {
    # A failed reader never displaces the current installation.
    $summary = & $sourceCli workspace-summary
    if ($LASTEXITCODE) { throw 'Disk Atlas could not verify the saved workspace. The installed app was preserved.' }
    $summary | ConvertFrom-Json | Out-Null
    $before = Take-State
    $register = -not $NoShortcuts -and $before.starts_with_windows
    $oldRun = if ($register) { Get-ItemPropertyValue -LiteralPath $runKey -Name $runName }
    if ($before.running) {
        & $sourceCli --history-stop
        if ($LASTEXITCODE) { throw 'Could not stop the Disk Atlas collector for the update.' }
        Wait-Collector $false
    }

    New-Item -ItemType Directory -Path $installed -Force | Out-Null
    Publish-Binary $sourceDesktop $desktopExe $rollbackExe
    $published = $true
    Publish-Binary $sourceCli $cliExe $rollbackCli
    if ($register -and $oldRun -ne ('"' + $desktopExe + '" --collector')) {
        Set-ItemProperty -LiteralPath $runKey -Name $runName -Value ('"' + $desktopExe + '" --collector')
    }
    if ($before.running) {
        $process = Start-Process -FilePath $desktopExe -ArgumentList '--collector' -WindowStyle Hidden -PassThru
        $restarted = $true
        Wait-Collector $true
        if ($process.HasExited) { throw 'The replacement collector exited during startup.' }
        $seen = $false
        $statusFile = Join-Path $data 'history\status.json'
        for ($attempt = 0; $attempt -lt 100; $attempt++) {
            try {
                $status = Get-Content -LiteralPath $statusFile -Raw | ConvertFrom-Json
                if ($status.Pid -eq $process.Id -and $status.State -eq 'Running' -and $status.Error -notlike 'Could not save a volume sample:*') {
                    $seen = $true
                    break
                }
            } catch { }
            if ($process.HasExited) { break }
            Start-Sleep -Milliseconds 100
        }
        if (-not $seen) { throw 'The new collector did not report a running native sample.' }
    }
} catch {
    if ($restarted) {
        & $sourceCli --history-stop
        Wait-Collector $false
    }
    if ($published -and (Test-Path -LiteralPath $rollbackExe -PathType Leaf)) {
        [IO.File]::Replace($rollbackExe, $desktopExe, [NullString]::Value)
    }
    if (Test-Path -LiteralPath $rollbackCli -PathType Leaf) {
        [IO.File]::Replace($rollbackCli, $cliExe, [NullString]::Value)
    }
    if ($register -and $oldRun) {
        Set-ItemProperty -LiteralPath $runKey -Name $runName -Value $oldRun
    }
    if ($before -and $before.running -and (Test-Path -LiteralPath $desktopExe -PathType Leaf) -and -not (Take-State).running) {
        Start-Process -FilePath $desktopExe -ArgumentList '--collector' -WindowStyle Hidden
    }
    throw
} finally {
    $env:DISK_ATLAS_DATA_DIR = $previousData
}

if (-not $NoShortcuts) {
    $shell = New-Object -ComObject WScript.Shell
    $programs = [Environment]::GetFolderPath('Programs')
    $desktop = [Environment]::GetFolderPath('DesktopDirectory')
    $alternateExe = Join-Path $local 'Programs\Disk Atlas Rust\Disk Atlas (Rust).exe'
    foreach ($file in @((Join-Path $PSScriptRoot 'Disk Atlas.lnk'), (Join-Path $programs 'Disk Atlas.lnk'), (Join-Path $desktop 'Disk Atlas.lnk'))) {
        $shortcut = $shell.CreateShortcut($file)
        $shortcut.TargetPath = $desktopExe
        $shortcut.Arguments = ''
        $shortcut.WorkingDirectory = $installed
        $shortcut.IconLocation = "$desktopExe,0"
        $shortcut.Description = 'Open Disk Atlas'
        $shortcut.Save()
    }
    if (-not $KeepPreviousRuntime) {
        $pins = Join-Path $env:APPDATA 'Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar'
    foreach ($name in @('Disk Atlas.lnk','Disk Atlas (Rust).lnk')) {
        $pin = Join-Path $pins $name
        if (Test-Path -LiteralPath $pin -PathType Leaf) {
            $shortcut = $shell.CreateShortcut($pin)
            if ($shortcut.TargetPath -eq $alternateExe -and $name -eq 'Disk Atlas (Rust).lnk') {
                Recycle-File $pin
            } elseif ($shortcut.TargetPath -eq $alternateExe) {
                $shortcut.TargetPath = $desktopExe
                $shortcut.WorkingDirectory = $installed
                $shortcut.IconLocation = "$desktopExe,0"
                $shortcut.Save()
            }
        }
    }
    foreach ($parent in @($PSScriptRoot, $programs)) {
        $oldLink = Join-Path $parent 'Disk Atlas (Rust).lnk'
        if ((Test-Path -LiteralPath $oldLink -PathType Leaf) -and
            $shell.CreateShortcut($oldLink).TargetPath -eq $alternateExe) {
            Recycle-File $oldLink
        }
    }
        Recycle-File $alternateExe
    }
}

if (-not $KeepPreviousRuntime) {
    if ($legacy) {
        foreach ($file in $legacyFiles) { Recycle-File (Join-Path $installed $file) }
    }
    Recycle-File $rollbackExe
    Recycle-File $rollbackCli
}
Write-Output "Installed Disk Atlas: $desktopExe"
