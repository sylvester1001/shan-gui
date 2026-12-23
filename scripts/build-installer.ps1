#Requires -Version 5.1
<#
.SYNOPSIS
    Builds the ShanGui release binary and compiles the Windows Inno Setup installer.

.DESCRIPTION
    1. Resolves the application version from the latest git tag (matching build.rs's
       SHANGUI_VERSION convention) with fallback to Cargo.toml's [package].version.
    2. Locates Inno Setup 6's ISCC.exe (PATH, standard Program Files / LocalAppData paths,
       and Uninstall registry). If missing, prints installation instructions and exits cleanly.
    3. Runs `cargo build --release` (unless -SkipBuild is specified).
    4. Compiles installer\ShanGui.iss to dist\ShanGui-Setup-<version>.exe.
    5. Generates dist\SHA256SUMS.txt.

.PARAMETER SkipBuild
    Skip `cargo build --release` and package the existing target\release\ShanGui.exe.

.PARAMETER Version
    Optional explicit version override (e.g. "1.0.0" or "v1.0.0").

.PARAMETER IsccPath
    Optional explicit path to ISCC.exe.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $false)]
    [switch]$SkipBuild,

    [Parameter(Mandatory = $false)]
    [string]$Version,

    [Parameter(Mandatory = $false)]
    [string]$IsccPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot    = Split-Path -Parent $PSScriptRoot
$CargoToml   = Join-Path $RepoRoot 'Cargo.toml'
$ReleaseExe  = Join-Path $RepoRoot 'target\release\ShanGui.exe'
$IssPath     = Join-Path $RepoRoot 'installer\ShanGui.iss'
$DistDir     = Join-Path $RepoRoot 'dist'

function Get-CargoPackageVersion {
    param([string]$Path)

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Cargo.toml not found at: $Path"
    }

    $inPackage = $false
    foreach ($line in (Get-Content -LiteralPath $Path)) {
        $trimmed = $line.Trim()
        if ($trimmed -match '^\[(.+)\]$') {
            $inPackage = ($Matches[1].Trim() -eq 'package')
            continue
        }
        if ($inPackage -and $trimmed -match '^version\s*=\s*"([^"]+)"') {
            return $Matches[1].Trim()
        }
    }

    throw "Could not parse [package] version from: $Path"
}

function Resolve-AppVersion {
    param([string]$Override)

    $raw = $null
    if (-not [string]::IsNullOrWhiteSpace($Override)) {
        $raw = $Override.Trim()
    }
    else {
        # Match build.rs's SHANGUI_VERSION convention: `git describe --tags --abbrev=0` first.
        $gitCmd = Get-Command git -ErrorAction SilentlyContinue
        if ($null -ne $gitCmd) {
            Push-Location $RepoRoot
            try {
                $prevEap = $ErrorActionPreference
                $ErrorActionPreference = 'Continue'
                $tagOut = (& git describe --tags --abbrev=0 2>$null)
                $gitExit = $LASTEXITCODE
                $ErrorActionPreference = $prevEap
                if ($gitExit -eq 0 -and -not [string]::IsNullOrWhiteSpace($tagOut)) {
                    $raw = ($tagOut | Select-Object -First 1).ToString().Trim()
                }
            }
            finally {
                Pop-Location
            }
        }

        if ([string]::IsNullOrWhiteSpace($raw)) {
            $raw = Get-CargoPackageVersion -Path $CargoToml
        }
    }

    $clean = $raw -replace '^[vV]', ''
    if ([string]::IsNullOrWhiteSpace($clean)) {
        throw "Resolved an empty version string from '$raw'."
    }

    # Build a 4-component numeric version (Major.Minor.Patch.Build) required by Inno Setup's VersionInfoVersion.
    $numericParts = @()
    if ($clean -match '^(\d+)(?:\.(\d+))?(?:\.(\d+))?(?:\.(\d+))?') {
        for ($i = 1; $i -le 4; $i++) {
            if ($null -ne $Matches[$i] -and $Matches[$i] -ne '') {
                $numericParts += $Matches[$i]
            }
            else {
                $numericParts += '0'
            }
        }
    }
    else {
        $numericParts = @('0', '1', '0', '0')
    }

    return [PSCustomObject]@{
        TagStyle = ('v' + $clean)
        Clean    = $clean
        Numeric  = ($numericParts -join '.')
    }
}

function Find-InnoSetupCompiler {
    param([string]$ExplicitPath)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $resolved = [System.IO.Path]::GetFullPath($ExplicitPath)
        if (Test-Path -LiteralPath $resolved -PathType Leaf) {
            return $resolved
        }
        throw "Specified ISCC.exe not found at: $resolved"
    }

    $onPath = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($null -ne $onPath -and -not [string]::IsNullOrWhiteSpace($onPath.Source)) {
        return $onPath.Source
    }

    $candidates = New-Object System.Collections.Generic.List[string]
    if (-not [string]::IsNullOrWhiteSpace(${env:ProgramFiles(x86)})) {
        $candidates.Add((Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'))
    }
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {
        $candidates.Add((Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'))
    }
    if (-not [string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        $candidates.Add((Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'))
    }

    # Check standard Inno Setup 6 Uninstall registry keys as an extra fallback.
    $regPaths = @(
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1',
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1',
        'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Inno Setup 6_is1'
    )
    foreach ($regPath in $regPaths) {
        if (Test-Path $regPath) {
            $props = Get-ItemProperty -Path $regPath -ErrorAction SilentlyContinue
            if ($null -ne $props -and $props.PSObject.Properties.Match('InstallLocation').Count -gt 0) {
                $installLoc = $props.InstallLocation
                if (-not [string]::IsNullOrWhiteSpace($installLoc)) {
                    $candidates.Add((Join-Path $installLoc 'ISCC.exe'))
                }
            }
        }
    }

    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }

    return $null
}

$verInfo = Resolve-AppVersion -Override $Version
Write-Host "ShanGui Installer Build" -ForegroundColor Cyan
Write-Host "  Version : $($verInfo.TagStyle) (Installer: $($verInfo.Clean), FileVersion: $($verInfo.Numeric))"
Write-Host "  Repo    : $RepoRoot"

$iscc = Find-InnoSetupCompiler -ExplicitPath $IsccPath
if ($null -eq $iscc) {
    Write-Host ''
    Write-Host 'ERROR: Inno Setup 6 compiler (ISCC.exe) was not found.' -ForegroundColor Red
    Write-Host 'Checked PATH, Program Files (x86)\Inno Setup 6, Program Files\Inno Setup 6, and %LocalAppData%\Programs\Inno Setup 6.' -ForegroundColor Yellow
    Write-Host ''
    Write-Host 'Install Inno Setup 6 via winget:' -ForegroundColor White
    Write-Host '  winget install JRSoftware.InnoSetup' -ForegroundColor Green
    Write-Host ''
    Write-Host 'Or download from: https://jrsoftware.org/isdl.php' -ForegroundColor White
    Write-Host 'Then re-run: .\scripts\build-installer.ps1' -ForegroundColor White
    exit 2
}

Write-Host "  ISCC    : $iscc"

if (-not $SkipBuild) {
    Write-Host ''
    Write-Host '[1/3] Building release binary (cargo build --release)...' -ForegroundColor Cyan
    Push-Location $RepoRoot
    try {
        & cargo build --release
        if ($LASTEXITCODE -ne 0) {
            Write-Host "ERROR: cargo build --release failed with exit code $LASTEXITCODE." -ForegroundColor Red
            exit $LASTEXITCODE
        }
    }
    finally {
        Pop-Location
    }
}
else {
    Write-Host ''
    Write-Host '[1/3] Skipping cargo build (-SkipBuild specified).' -ForegroundColor Yellow
}

if (-not (Test-Path -LiteralPath $ReleaseExe -PathType Leaf)) {
    Write-Host "ERROR: Release executable not found at: $ReleaseExe" -ForegroundColor Red
    Write-Host 'Run without -SkipBuild or run `cargo build --release` first.' -ForegroundColor Yellow
    exit 1
}

if (-not (Test-Path -LiteralPath $IssPath -PathType Leaf)) {
    Write-Host "ERROR: Inno Setup script not found at: $IssPath" -ForegroundColor Red
    exit 1
}

if (-not (Test-Path -LiteralPath $DistDir -PathType Container)) {
    $null = New-Item -ItemType Directory -Path $DistDir -Force
}

Write-Host ''
Write-Host '[2/3] Compiling Inno Setup installer...' -ForegroundColor Cyan
& $iscc `
    "/DAppVersion=$($verInfo.Clean)" `
    "/DAppVersionNumeric=$($verInfo.Numeric)" `
    "/O$DistDir" `
    $IssPath

if ($LASTEXITCODE -ne 0) {
    Write-Host "ERROR: ISCC.exe failed with exit code $LASTEXITCODE." -ForegroundColor Red
    exit $LASTEXITCODE
}

$installerName = "ShanGui-Setup-$($verInfo.Clean).exe"
$installerPath = Join-Path $DistDir $installerName
if (-not (Test-Path -LiteralPath $installerPath -PathType Leaf)) {
    Write-Host "ERROR: Expected installer output was not created at: $installerPath" -ForegroundColor Red
    exit 1
}

Write-Host ''
Write-Host '[3/3] Generating dist\SHA256SUMS.txt...' -ForegroundColor Cyan
$hashObj      = Get-FileHash -LiteralPath $installerPath -Algorithm SHA256
$hashHex      = $hashObj.Hash.ToLowerInvariant()
$checksumFile = Join-Path $DistDir 'SHA256SUMS.txt'
$checksumLine = "$hashHex  $installerName`n"
$utf8NoBom    = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($checksumFile, $checksumLine, $utf8NoBom)

$sizeMb = [Math]::Round((Get-Item -LiteralPath $installerPath).Length / 1MB, 2)
Write-Host ''
Write-Host 'Installer build completed successfully!' -ForegroundColor Green
Write-Host "  Installer : $installerPath ($sizeMb MB)"
Write-Host "  SHA-256   : $hashHex"
Write-Host "  Checksums : $checksumFile"
