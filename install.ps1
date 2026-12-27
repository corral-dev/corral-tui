#Requires -Version 5.1
<#
.SYNOPSIS
    Install or upgrade native Windows Corral TUI and bundled psmux (ConPTY multiplexer) without WSL.

.DESCRIPTION
    Installs corral-tui-rs.exe (plus corral.exe when present) and psmux.exe into
    %LOCALAPPDATA%\Corral\bin, verifies SHA256SUMS, safely replaces running binaries
    via rename-then-move, adds the directory to the current user's PATH, and verifies
    the installation.

.EXAMPLE
    irm https://raw.githubusercontent.com/corral-dev/corral-tui/main/install.ps1 | iex

.EXAMPLE
    .\install.ps1 -Version v1.0.26

.EXAMPLE
    .\install.ps1 -LocalBinDir .\dist-win
#>
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Corral\bin"),
    [string]$LocalBinDir = "",
    [string]$Version = "latest",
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

function Install-FileSafe([string]$SourcePath, [string]$DestPath) {
    $parent = Split-Path -Parent $DestPath
    if (-not (Test-Path $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    $leaf = Split-Path -Leaf $DestPath
    $stamp = "$PID.$([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())"
    $tmpNew = Join-Path $parent "$leaf.new.$stamp"
    $backup = Join-Path $parent "$leaf.old.$stamp"

    Copy-Item -Path $SourcePath -Destination $tmpNew -Force
    $movedOld = $false
    try {
        if (Test-Path $DestPath) {
            Move-Item -Path $DestPath -Destination $backup -Force
            $movedOld = $true
        }
        Move-Item -Path $tmpNew -Destination $DestPath -Force
    } catch {
        Remove-Item -Path $tmpNew -Force -ErrorAction SilentlyContinue
        if ($movedOld -and (Test-Path $backup) -and -not (Test-Path $DestPath)) {
            Move-Item -Path $backup -Destination $DestPath -Force -ErrorAction SilentlyContinue
        }
        throw
    }
    if ($movedOld) {
        Remove-Item -Path $backup -Force -ErrorAction SilentlyContinue
    }
}

function Remove-StaleOldFiles([string]$Dir) {
    if (-not (Test-Path $Dir)) { return }
    Get-ChildItem -Path $Dir -File -ErrorAction SilentlyContinue | Where-Object {
        $n = $_.Name.ToLowerInvariant()
        ($n.StartsWith("corral-tui-rs") -or $n.StartsWith("corral.") -or $n.StartsWith("psmux")) -and
        ($n.EndsWith(".old") -or $n.Contains(".old."))
    } | ForEach-Object {
        Remove-Item -Path $_.FullName -Force -ErrorAction SilentlyContinue
    }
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

function Install-Psmux([string]$TargetDir, [string]$PsmuxVer) {
    $psmuxExe = Join-Path $TargetDir "psmux.exe"
    if ($LocalBinDir -ne "" -and (Test-Path (Join-Path $LocalBinDir "psmux.exe"))) {
        Install-FileSafe -SourcePath (Join-Path $LocalBinDir "psmux.exe") -DestPath $psmuxExe
        return
    }
    if ((Test-Path $psmuxExe) -and $PsmuxVer -eq "latest") {
        # Keep an existing working psmux during Corral upgrades to avoid unnecessary downloads.
        return
    }

    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "x64" }
    $apiUrl = if ($PsmuxVer -eq "latest") {
        "https://api.github.com/repos/psmux/psmux/releases/latest"
    } else {
        "https://api.github.com/repos/psmux/psmux/releases/tags/$PsmuxVer"
    }

    Write-Step "Fetching psmux ($PsmuxVer, windows-$arch)..."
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
        Install-FileSafe -SourcePath $found.FullName -DestPath $psmuxExe
        Write-Host "Installed psmux $($rel.tag_name) -> $psmuxExe" -ForegroundColor Green
    } finally {
        Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
    }
}

function Verify-ArchiveSha256([string]$ArchivePath, [string]$ArchiveName, [string]$SumsUrl) {
    $tmpSums = "$ArchivePath.SHA256SUMS"
    try {
        Invoke-WebRequest -Uri $SumsUrl -OutFile $tmpSums -UseBasicParsing
    } catch {
        throw "Failed to download SHA256SUMS from $SumsUrl : $_"
    }
    try {
        $expected = $null
        foreach ($line in (Get-Content -Path $tmpSums)) {
            $trim = $line.Trim()
            if ($trim -eq "" -or $trim.StartsWith("#")) { continue }
            $parts = $trim -split "\s+"
            if ($parts.Length -ge 2) {
                $name = $parts[1].TrimStart("*")
                if ($name -eq $ArchiveName) {
                    $expected = $parts[0].ToLowerInvariant()
                    break
                }
            }
        }
        if (-not $expected) {
            throw "SHA256SUMS does not contain an entry for $ArchiveName."
        }
        $actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $expected) {
            throw "SHA-256 mismatch for $ArchiveName (expected $expected, got $actual)."
        }
    } finally {
        Remove-Item -Path $tmpSums -Force -ErrorAction SilentlyContinue
    }
}

function Resolve-LatestReleaseTag([string]$Repo) {
    # Prefer web redirect to avoid unauthenticated GitHub REST API 60 req/hr rate limits.
    try {
        $req = [System.Net.HttpWebRequest]::Create("https://github.com/$Repo/releases/latest")
        $req.UserAgent = "corral-installer"
        $req.AllowAutoRedirect = $true
        $resp = $req.GetResponse()
        try {
            $finalUri = $resp.ResponseUri.AbsoluteUri
            if ($finalUri -match "/releases/tag/([^/?#]+)") {
                return $Matches[1]
            }
        } finally {
            $resp.Close()
        }
    } catch {
        # Fall back to GitHub REST API below.
    }
    $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "corral-installer" }
    return $rel.tag_name
}

function Install-BundledPlugins([string]$SourcePluginsDir, [string]$TargetBinDir) {
    if (-not (Test-Path $SourcePluginsDir)) { return }
    $prefixDir = Split-Path -Parent $TargetBinDir
    if ([string]::IsNullOrWhiteSpace($prefixDir)) { return }
    $sharePluginsDir = Join-Path $prefixDir "share\corral\plugins"
    $stamp = "$PID.$([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())"
    $parentDir = Split-Path -Parent $sharePluginsDir
    New-Item -ItemType Directory -Force -Path $parentDir | Out-Null
    $stagingDir = Join-Path $parentDir "plugins.new.$stamp"
    $backupDir = Join-Path $parentDir "plugins.old.$stamp"
    try {
        New-Item -ItemType Directory -Force -Path $stagingDir | Out-Null
        Get-ChildItem -Path $SourcePluginsDir -Directory | Where-Object {
            Test-Path (Join-Path $_.FullName "plugin.json")
        } | ForEach-Object {
            $dstPlugin = Join-Path $stagingDir $_.Name
            Copy-Item -Path $_.FullName -Destination $dstPlugin -Recurse -Force
        }
        $hadOld = Test-Path $sharePluginsDir
        if ($hadOld) {
            Move-Item -Path $sharePluginsDir -Destination $backupDir -Force
        }
        Move-Item -Path $stagingDir -Destination $sharePluginsDir -Force
        if ($hadOld) {
            Remove-Item -Recurse -Force $backupDir -ErrorAction SilentlyContinue
        }
        Write-Host "Synced official plugins -> $sharePluginsDir" -ForegroundColor Green
    } catch {
        Remove-Item -Recurse -Force $stagingDir -ErrorAction SilentlyContinue
        if ((Test-Path $backupDir) -and -not (Test-Path $sharePluginsDir)) {
            Move-Item -Path $backupDir -Destination $sharePluginsDir -Force -ErrorAction SilentlyContinue
        }
        throw
    }
}

function Install-CorralBinaries([string]$TargetDir) {
    if ($LocalBinDir -ne "") {
        Write-Step "Installing Corral binaries from $LocalBinDir..."
        $copied = 0
        foreach ($name in @("corral-tui-rs.exe", "corral.exe")) {
            $src = Join-Path $LocalBinDir $name
            if (Test-Path $src) {
                Install-FileSafe -SourcePath $src -DestPath (Join-Path $TargetDir $name)
                $copied++
            }
        }
        $localPlugins = Join-Path $LocalBinDir "plugins"
        if (Test-Path $localPlugins) {
            Install-BundledPlugins -SourcePluginsDir $localPlugins -TargetBinDir $TargetDir
        }
        if ($copied -eq 0) {
            throw "No corral-tui-rs.exe or corral.exe found in $LocalBinDir."
        }
        return
    }

    $tag = if ($Version -eq "latest" -or [string]::IsNullOrWhiteSpace($Version)) {
        Resolve-LatestReleaseTag -Repo $CorralRepo
    } else {
        if ($Version.StartsWith("v") -or $Version.StartsWith("V")) { $Version } else { "v$Version" }
    }
    $verNum = $tag.TrimStart("v", "V")
    $archiveName = "corral-$verNum-x86_64-pc-windows-gnu.zip"
    $baseUrl = "https://github.com/$CorralRepo/releases/download/$tag"
    $archiveUrl = "$baseUrl/$archiveName"
    $sumsUrl = "$baseUrl/SHA256SUMS"

    Write-Step "Downloading Corral $tag ($archiveName)..."
    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("corral-win-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
    try {
        $zipPath = Join-Path $tmpDir $archiveName
        Invoke-WebRequest -Uri $archiveUrl -OutFile $zipPath -UseBasicParsing
        Verify-ArchiveSha256 -ArchivePath $zipPath -ArchiveName $archiveName -SumsUrl $sumsUrl

        $extractDir = Join-Path $tmpDir "out"
        Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force

        $installed = 0
        foreach ($name in @("corral-tui-rs.exe", "corral.exe", "corral.cmd")) {
            $found = Get-ChildItem -Path $extractDir -Recurse -File -Filter $name | Select-Object -First 1
            if ($found) {
                Install-FileSafe -SourcePath $found.FullName -DestPath (Join-Path $TargetDir $name)
                $installed++
            }
        }
        if ($installed -eq 0) {
            throw "No Corral binaries found inside $archiveName."
        }
        $extractedPlugins = Get-ChildItem -Path $extractDir -Recurse -Directory -Filter "plugins" | Where-Object {
            Get-ChildItem -Path $_.FullName -Directory -ErrorAction SilentlyContinue | Where-Object {
                Test-Path (Join-Path $_.FullName "plugin.json")
            }
        } | Select-Object -First 1
        if ($extractedPlugins) {
            Install-BundledPlugins -SourcePluginsDir $extractedPlugins.FullName -TargetBinDir $TargetDir
        }
    } finally {
        Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
    }
}

Write-Step "Installing Corral (native Windows) to $InstallDir"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

Install-CorralBinaries -TargetDir $InstallDir
Install-Psmux -TargetDir $InstallDir -PsmuxVer $PsmuxVersion
Remove-StaleOldFiles -Dir $InstallDir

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
# Always use --help so older releases (<= v1.0.26 without --version) never launch the interactive TUI.
$tuiVer = (& (Join-Path $InstallDir "corral-tui-rs.exe") --help | Select-Object -First 1)
Write-Host "  tui   : $tuiVer"
Write-Host ""
Write-Host "Corral installed successfully! Open a new Windows Terminal and run: corral" -ForegroundColor Green
