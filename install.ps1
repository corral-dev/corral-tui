#Requires -Version 5.1
<#
.SYNOPSIS
    Install native Windows Corral TUI and bundled psmux (ConPTY multiplexer) without WSL.

.DESCRIPTION
    Installs corral-tui-rs.exe (plus corral.exe when present) and psmux.exe into
    %LOCALAPPDATA%\Corral\bin, adds the directory to the current user's PATH, and
    verifies the installation.

.EXAMPLE
    irm https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.ps1 | iex

.EXAMPLE
    .\install.ps1 -LocalBinDir .\dist-win
#>
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Corral\bin"),
    [string]$LocalBinDir = "",
    [string]$PsmuxVersion = "latest",
    [string]$CorralRepo = "corral-dev/corral-tui",
    [switch]$SkipPathUpdate
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Ensure-UserPath([string]$Dir) {
    $currentUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @()
    if (-not [string]::IsNullOrWhiteSpace($currentUserPath)) {
        $entries = $currentUserPath.Split(';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }
    $normTarget = $Dir.TrimEnd('\').ToLowerInvariant()
    $exists = $false
    foreach ($entry in $entries) {
        if ($entry.TrimEnd('\').ToLowerInvariant() -eq $normTarget) {
            $exists = $true
            break
        }
    }
    if (-not $exists) {
        $newPath = if ($entries.Count -gt 0) { ($entries + $Dir) -join ';' } else { $Dir }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "Added $Dir to User PATH." -ForegroundColor Green
    }
    $procEntries = $env:PATH.Split(';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    $inProc = $false
    foreach ($entry in $procEntries) {
        if ($entry.TrimEnd('\').ToLowerInvariant() -eq $normTarget) {
            $inProc = $true
            break
        }
    }
    if (-not $inProc) {
        $env:PATH = "$Dir;$env:PATH"
    }
}

function Install-Psmux([string]$TargetDir, [string]$Version) {
    $psmuxExe = Join-Path $TargetDir "psmux.exe"
    if ((Test-Path $psmuxExe) -and $LocalBinDir -ne "" -and (Test-Path (Join-Path $LocalBinDir "psmux.exe"))) {
        Copy-Item -Path (Join-Path $LocalBinDir "psmux.exe") -Destination $psmuxExe -Force
        return
    }
    if ($LocalBinDir -ne "" -and (Test-Path (Join-Path $LocalBinDir "psmux.exe"))) {
        Copy-Item -Path (Join-Path $LocalBinDir "psmux.exe") -Destination $psmuxExe -Force
        return
    }

    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "x64" }
    $apiUrl = if ($Version -eq "latest") {
        "https://api.github.com/repos/psmux/psmux/releases/latest"
    } else {
        "https://api.github.com/repos/psmux/psmux/releases/tags/$Version"
    }

    Write-Step "Fetching psmux ($Version, windows-$arch)..."
    $rel = Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "corral-installer" }
    $pattern = "windows-$arch\.zip$"
    $asset = $rel.assets | Where-Object { $_.name -match $pattern } | Select-Object -First 1
    if (-not $asset) {
        throw "Could not find psmux Windows ($arch) zip asset in release $($rel.tag_name)."
    }

    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("corral-psmux-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
    try {
        $zipPath = Join-Path $tmpDir $asset.name
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath -UseBasicParsing
        $extractDir = Join-Path $tmpDir "out"
        Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
        $found = Get-ChildItem -Path $extractDir -Recurse -Filter "psmux.exe" | Select-Object -First 1
        if (-not $found) {
            throw "psmux.exe not found inside $($asset.name)."
        }
        Copy-Item -Path $found.FullName -Destination $psmuxExe -Force
        Write-Host "Installed psmux $($rel.tag_name) -> $psmuxExe" -ForegroundColor Green
    } finally {
        Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
    }
}

function Install-CorralBinaries([string]$TargetDir) {
    if ($LocalBinDir -ne "") {
        Write-Step "Installing Corral binaries from $LocalBinDir..."
        $copied = 0
        foreach ($name in @("corral-tui-rs.exe", "corral.exe")) {
            $src = Join-Path $LocalBinDir $name
            if (Test-Path $src) {
                Copy-Item -Path $src -Destination (Join-Path $TargetDir $name) -Force
                $copied++
            }
        }
        if ($copied -eq 0) {
            throw "No corral-tui-rs.exe or corral.exe found in $LocalBinDir."
        }
        return
    }

    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "x64" }
    Write-Step "Fetching latest Corral Windows ($arch) release from $CorralRepo..."
    $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$CorralRepo/releases/latest" -Headers @{ "User-Agent" = "corral-installer" }
    $asset = $rel.assets | Where-Object { $_.name -match "windows.*$arch.*\.zip$|x86_64-pc-windows.*\.zip$" } | Select-Object -First 1
    if (-not $asset) {
        throw "No Windows release asset found in $CorralRepo $($rel.tag_name) yet. Build locally and run with -LocalBinDir."
    }

    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("corral-win-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
    try {
        $zipPath = Join-Path $tmpDir $asset.name
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath -UseBasicParsing
        Expand-Archive -Path $zipPath -DestinationPath $TargetDir -Force
    } finally {
        Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
    }
}

Write-Step "Installing Corral (native Windows) to $InstallDir"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

Install-CorralBinaries -TargetDir $InstallDir
Install-Psmux -TargetDir $InstallDir -Version $PsmuxVersion

# Provide a lightweight `corral.cmd` launcher when full corral.exe is not bundled yet.
$corralExe = Join-Path $InstallDir "corral.exe"
$corralCmd = Join-Path $InstallDir "corral.cmd"
if (-not (Test-Path $corralExe)) {
    Set-Content -Path $corralCmd -Encoding ASCII -Value "@echo off`r`n""%~dp0corral-tui-rs.exe"" %*`r`n"
}

if (-not $SkipPathUpdate) {
    Ensure-UserPath -Dir $InstallDir
}

Write-Step "Verifying installation..."
$psmuxVer = (& (Join-Path $InstallDir "psmux.exe") -V) -join " | "
Write-Host "  psmux : $psmuxVer"
$tuiHelp = (& (Join-Path $InstallDir "corral-tui-rs.exe") --help | Select-Object -First 1)
Write-Host "  tui   : $tuiHelp"
Write-Host ""
Write-Host "Corral installed successfully! Open a new Windows Terminal and run: corral" -ForegroundColor Green
