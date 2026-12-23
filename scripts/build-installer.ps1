[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$StageOnly,
    [string]$Version
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$cargoTomlPath = Join-Path $repoRoot 'Cargo.toml'
$releaseDir = Join-Path $repoRoot 'target\release'
$distDir = Join-Path $repoRoot 'dist'
$stageDir = Join-Path $distDir 'stage'
$issPath = Join-Path $repoRoot 'installer\rustplay.iss'

if (-not $Version) {
    $inWorkspacePackage = $false
    foreach ($line in Get-Content -LiteralPath $cargoTomlPath) {
        if ($line -match '^\s*\[(.+)\]\s*$') {
            $inWorkspacePackage = ($Matches[1].Trim() -eq 'workspace.package')
            continue
        }
        if ($inWorkspacePackage -and $line -match '^\s*version\s*=\s*"([^"]+)"') {
            $Version = $Matches[1]
            break
        }
    }
    if (-not $Version) {
        throw "Could not determine version from [workspace.package] in $cargoTomlPath"
    }
}

Write-Host "RustPlay installer version: $Version"

if (-not $SkipBuild) {
    Write-Host 'Building release binary (airplay-app)...'
    Push-Location $repoRoot
    try {
        & cargo build --release -p airplay-app
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release -p airplay-app failed with exit code $LASTEXITCODE"
        }
    }
    finally {
        Pop-Location
    }
}

$exePath = Join-Path $releaseDir 'airplay-app.exe'
if (-not (Test-Path -LiteralPath $exePath)) {
    throw "Release binary not found at $exePath"
}

if (Test-Path -LiteralPath $stageDir) {
    Remove-Item -LiteralPath $stageDir -Recurse -Force
}
New-Item -ItemType Directory -Path $stageDir -Force | Out-Null

Copy-Item -LiteralPath $exePath -Destination (Join-Path $stageDir 'RustPlay.exe')

$dlls = @(Get-ChildItem -LiteralPath $releaseDir -Filter '*.dll' -File -ErrorAction SilentlyContinue)
foreach ($dll in $dlls) {
    Copy-Item -LiteralPath $dll.FullName -Destination $stageDir
}
if ($dlls.Count -eq 0) {
    Write-Warning "No *.dll files found in $releaseDir. Ensure FFmpeg DLLs are present if building the full version."
}
else {
    Write-Host "Staged $($dlls.Count) DLL file(s)."
}

Copy-Item -LiteralPath (Join-Path $repoRoot 'LICENSE') -Destination (Join-Path $stageDir 'LICENSE.txt')
Copy-Item -LiteralPath (Join-Path $repoRoot 'crates\airplay-fairplay\LICENSE') -Destination (Join-Path $stageDir 'LICENSE-fairplay.txt')
Copy-Item -LiteralPath (Join-Path $repoRoot 'crates\airplay-fairplay\PROVENANCE.md') -Destination (Join-Path $stageDir 'PROVENANCE.md')

$ffmpegLicense = Join-Path $repoRoot 'third_party\ffmpeg\LICENSE.txt'
if (Test-Path -LiteralPath $ffmpegLicense) {
    Copy-Item -LiteralPath $ffmpegLicense -Destination (Join-Path $stageDir 'LICENSE-ffmpeg.txt')
}

if ($StageOnly) {
    Write-Host "Staged installer files in ${stageDir}:"
    Get-ChildItem -LiteralPath $stageDir -File | Sort-Object Name | ForEach-Object {
        $sizeMb = [math]::Round($_.Length / 1MB, 2)
        Write-Host ("  {0,-28} {1,8:N2} MB" -f $_.Name, $sizeMb)
    }
    exit 0
}

$isccCandidates = @()
$isccCmd = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
if ($isccCmd) {
    $isccCandidates += $isccCmd.Source
}
$isccCandidates += @(
    'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
    'C:\Program Files\Inno Setup 6\ISCC.exe',
    (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe')
)
$iscc = $isccCandidates | Where-Object { $_ -and (Test-Path -LiteralPath $_) } | Select-Object -First 1

if (-not $iscc) {
    Write-Error 'Inno Setup 6 compiler (ISCC.exe) not found. Install it with: winget install JRSoftware.InnoSetup'
    exit 1
}

Write-Host "Compiling installer with: $iscc"
& $iscc "/DMyAppVersion=$Version" "/DStageDir=$stageDir" "/DOutputDir=$distDir" $issPath
if ($LASTEXITCODE -ne 0) {
    throw "ISCC.exe failed with exit code $LASTEXITCODE"
}

$installerPath = Join-Path $distDir 'RustPlay-Setup.exe'
if (-not (Test-Path -LiteralPath $installerPath)) {
    throw "Expected installer output not found at $installerPath"
}

$sizeMb = [math]::Round((Get-Item -LiteralPath $installerPath).Length / 1MB, 2)
Write-Host "Installer built successfully: $installerPath ($sizeMb MB)"
