# Symmetric clean per-user uninstaller for script-installed rasklad on Windows.
# - Refuses to delete MSI-managed files (guides user to standard MSI uninstall)
# - Stops only processes matching the exact installed executable path
# - Preserves HKCU\Environment\Path RegistryValueKind and unexpanded %VAR% tokens

param(
    [switch]$PurgeConfig
)

$ErrorActionPreference = "Stop"

$RegMetaPath = "HKCU:\Software\kissabmi\rasklad"
if (Test-Path $RegMetaPath) {
    $Method = (Get-ItemProperty -Path $RegMetaPath -Name "InstallMethod" -ErrorAction SilentlyContinue).InstallMethod
    if ($Method -eq "msi") {
        throw "rasklad was installed via MSI. Please uninstall it from Windows Settings -> Installed apps (or msiexec /x) so Windows Installer stays consistent."
    }
}

$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\rasklad"
$ExePath = Join-Path $InstallDir "rasklad.exe"
$ManifestPath = Join-Path $InstallDir ".rasklad-script-install.json"

if (-not (Test-Path $ManifestPath)) {
    throw "No script-install manifest found at $ManifestPath. Refusing to delete unmanaged directory $InstallDir."
}

$Manifest = Get-Content -Raw $ManifestPath | ConvertFrom-Json

# Stop ONLY processes running from our exact installed executable path.
$MatchingProcs = Get-Process -Name "rasklad" -ErrorAction SilentlyContinue | Where-Object {
    try { $_.Path -and ([string]::Equals($_.Path, $ExePath, [System.StringComparison]::OrdinalIgnoreCase)) } catch { $false }
}
if ($MatchingProcs) {
    if (Test-Path $ExePath) {
        try { & $ExePath stop | Out-Null } catch {}
    }
    foreach ($p in $MatchingProcs) {
        if (-not $p.HasExited) {
            $null = $p.WaitForExit(3000)
        }
        if (-not $p.HasExited) {
            Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
            $null = $p.WaitForExit(2000)
        }
    }
}

# Remove HKCU Run entry only if it points to our executable.
$RunKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$RunVal = (Get-ItemProperty -Path $RunKey -Name "rasklad" -ErrorAction SilentlyContinue).rasklad
if ($RunVal -and $RunVal.IndexOf($ExePath, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
    Remove-ItemProperty -Path $RunKey -Name "rasklad" -ErrorAction SilentlyContinue
}

# Remove InstallDir from HKCU\Environment\Path only if install.ps1 added it, preserving %VAR% tokens.
if ($Manifest.added_to_path) {
    $EnvKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    try {
        $RawPath = $EnvKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if ($RawPath) {
            $Kind = try { $EnvKey.GetValueKind("Path") } catch { [Microsoft.Win32.RegistryValueKind]::ExpandString }
            $Filtered = ($RawPath -split ';' | Where-Object {
                $_ -ne "" -and (-not [string]::Equals($_.TrimEnd('\'), $InstallDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase))
            }) -join ';'
            $EnvKey.SetValue("Path", $Filtered, $Kind)
        }
    } finally {
        $EnvKey.Close()
    }
}

# Remove only files recorded in the manifest + the manifest itself, then directory if empty.
foreach ($fname in $Manifest.files) {
    $target = Join-Path $InstallDir $fname
    if (Test-Path $target) {
        Remove-Item -Force $target
    }
}
Remove-Item -Force -ErrorAction SilentlyContinue $ManifestPath

if ((Test-Path $InstallDir) -and (@(Get-ChildItem -Force -Path $InstallDir).Count -eq 0)) {
    Remove-Item -Force $InstallDir
}

if ($PurgeConfig) {
    $CfgDir = Join-Path $env:APPDATA "rasklad"
    if (Test-Path $CfgDir) {
        Remove-Item -Recurse -Force $CfgDir
    }
}

Write-Host "rasklad cleanly uninstalled."
