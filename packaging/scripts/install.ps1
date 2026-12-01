# Per-user Windows installer for rasklad (zero UAC / no Administrator required)
# - Detects true OS architecture (rejects unsupported 32-bit x86)
# - Verifies SHA-256 against SHA256SUMS.txt from GitHub Releases
# - Safe in-place upgrades: stops only the exact installed executable path, replaces files, restores running state
# - Preserves HKCU\Environment\Path RegistryValueKind and unexpanded %VAR% tokens
# - Refuses to clobber an existing MSI installation

param(
    [string]$Version = "latest",
    [string]$Repo = "kissabmi/rasklad",
    [string]$LocalExe = "",
    [switch]$EnableAutostart,
    [switch]$StartNow
)

$ErrorActionPreference = "Stop"

$OsArch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
$Arch = switch ($OsArch) {
    "X64"   { "x86_64" }
    "Arm64" { "aarch64" }
    default { throw "Unsupported Windows OS architecture: $OsArch (rasklad supports 64-bit x86_64 and ARM64)" }
}

$RegMetaPath = "HKCU:\Software\kissabmi\rasklad"
if (Test-Path $RegMetaPath) {
    $Method = (Get-ItemProperty -Path $RegMetaPath -Name "InstallMethod" -ErrorAction SilentlyContinue).InstallMethod
    if ($Method -eq "msi") {
        throw "rasklad is already installed via MSI. Please upgrade or uninstall it via Windows Settings / MSI rather than install.ps1."
    }
}

$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\rasklad"
$ExePath = Join-Path $InstallDir "rasklad.exe"
$ManifestPath = Join-Path $InstallDir ".rasklad-script-install.json"

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("rasklad-install-" + [System.Guid]::NewGuid().ToString("N"))
$StageDir = Join-Path $TmpDir "stage"
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

try {
    if ($LocalExe -ne "") {
        $ResolvedLocal = (Resolve-Path $LocalExe).Path
        Copy-Item -Force $ResolvedLocal (Join-Path $StageDir "rasklad.exe")
        $LocalDir = Split-Path -Parent $ResolvedLocal
        $RepoRoot = if ($PSScriptRoot) { Split-Path -Parent (Split-Path -Parent $PSScriptRoot) } else { "" }
        foreach ($pair in @(
            @("LICENSE", "LICENSE"),
            @("LICENSE-DATA", "LICENSE-DATA"),
            @("data\LICENSE-DATA", "LICENSE-DATA"),
            @("THIRD_PARTY_LICENSES.md", "THIRD_PARTY_LICENSES.md")
        )) {
            $dst = Join-Path $StageDir $pair[1]
            if (Test-Path $dst) { continue }
            $cand1 = Join-Path $LocalDir $pair[0]
            $cand2 = if ($RepoRoot) { Join-Path $RepoRoot $pair[0] } else { "" }
            if (Test-Path $cand1) {
                Copy-Item -Force $cand1 $dst
            } elseif ($cand2 -and (Test-Path $cand2)) {
                Copy-Item -Force $cand2 $dst
            }
        }
    } else {
        $ZipName = "rasklad-windows-$Arch.zip"
        if ($Version -eq "latest") {
            $BaseUrl = "https://github.com/$Repo/releases/latest/download"
        } else {
            $BaseUrl = "https://github.com/$Repo/releases/download/$Version"
        }

        $ZipPath = Join-Path $TmpDir $ZipName
        $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"

        Write-Host "Downloading $ZipName and SHA256SUMS.txt..."
        Invoke-WebRequest -Uri "$BaseUrl/$ZipName" -OutFile $ZipPath
        Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath

        $ExpectedLine = Get-Content $SumsPath | Where-Object { $_ -match "\s+\*?(\./)?$([regex]::Escape($ZipName))$" } | Select-Object -First 1
        if (-not $ExpectedLine) {
            throw "Checksum entry for $ZipName missing from SHA256SUMS.txt"
        }
        $ExpectedHash = ($ExpectedLine -split '\s+')[0].Trim().ToLowerInvariant()
        $ActualHash = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLowerInvariant()
        if ($ActualHash -ne $ExpectedHash) {
            throw "SHA-256 mismatch for $ZipName! Expected $ExpectedHash, got $ActualHash"
        }
        Write-Host "SHA-256 verified: $ActualHash"

        Expand-Archive -Force -Path $ZipPath -DestinationPath $StageDir
    }

    if (-not (Test-Path (Join-Path $StageDir "rasklad.exe"))) {
        throw "Staged package does not contain rasklad.exe"
    }

    # Check if an existing agent from this exact InstallDir is running and stop it cleanly before replacing files.
    $WasRunning = $false
    $RunningProcs = Get-Process -Name "rasklad" -ErrorAction SilentlyContinue | Where-Object {
        try { $_.Path -and ([string]::Equals($_.Path, $ExePath, [System.StringComparison]::OrdinalIgnoreCase)) } catch { $false }
    }
    if ($RunningProcs) {
        $WasRunning = $true
        if (Test-Path $ExePath) {
            try { & $ExePath stop | Out-Null } catch {}
        }
        foreach ($p in $RunningProcs) {
            if (-not $p.HasExited) {
                $null = $p.WaitForExit(4000)
            }
            if (-not $p.HasExited) {
                Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
                $null = $p.WaitForExit(2000)
            }
        }
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $InstalledFiles = @()
    Get-ChildItem -Path $StageDir -File | ForEach-Object {
        Copy-Item -Force $_.FullName (Join-Path $InstallDir $_.Name)
        $InstalledFiles += $_.Name
    }

    # Read & update HKCU\Environment\Path preserving RegistryValueKind and unexpanded %VAR% tokens.
    $AddedToPath = $false
    if (Test-Path $ManifestPath) {
        try {
            $Prev = Get-Content -Raw $ManifestPath | ConvertFrom-Json
            if ($Prev.added_to_path) { $AddedToPath = $true }
        } catch {}
    }

    $EnvKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    try {
        $RawPath = $EnvKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $Kind = try { $EnvKey.GetValueKind("Path") } catch { [Microsoft.Win32.RegistryValueKind]::ExpandString }
        $Parts = @()
        if ($RawPath) {
            $Parts = $RawPath -split ';' | Where-Object { $_ -ne "" }
        }
        $AlreadyPresent = $false
        foreach ($seg in $Parts) {
            if ([string]::Equals($seg.TrimEnd('\'), $InstallDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase)) {
                $AlreadyPresent = $true
                break
            }
        }
        if (-not $AlreadyPresent) {
            $NewValue = (@($Parts) + $InstallDir) -join ';'
            $EnvKey.SetValue("Path", $NewValue, $Kind)
            $AddedToPath = $true
        }
    } finally {
        $EnvKey.Close()
    }

    $Manifest = [ordered]@{
        install_method = "script"
        install_dir    = $InstallDir
        added_to_path  = $AddedToPath
        files          = $InstalledFiles
    }
    $Manifest | ConvertTo-Json | Set-Content -Encoding UTF8 -Path $ManifestPath

    if ($EnableAutostart) {
        Set-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run" -Name "rasklad" -Value "`"$ExePath`" agent"
        Write-Host "Enabled per-user autostart (HKCU\...\Run\rasklad)."
    }

    if ($StartNow -or $WasRunning) {
        Start-Process -FilePath $ExePath -ArgumentList "agent" -WindowStyle Hidden
        Write-Host "Started rasklad agent in background."
    }

    Write-Host "Installed rasklad into $InstallDir"
    Write-Host "Open a new terminal and run: rasklad doctor"
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $TmpDir
}
