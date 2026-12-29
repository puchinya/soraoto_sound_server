param(
    [string]$SourceDir = "",
    [string]$OutputDir = "",
    [string]$OutputBaseFilename = "SoraotoSoundServer-windows-x64-setup"
)

$ErrorActionPreference = 'Stop'

$RootDir = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path $RootDir 'target\release'
} else {
    $OutputDir = [IO.Path]::GetFullPath($OutputDir)
}
if ([string]::IsNullOrWhiteSpace($SourceDir)) {
    $SourceDir = Join-Path $OutputDir 'SoraotoSoundServer'
} else {
    $SourceDir = [IO.Path]::GetFullPath($SourceDir)
}

if (-not (Test-Path -LiteralPath (Join-Path $SourceDir 'SoraotoSoundServer.exe') -PathType Leaf)) {
    throw "Missing staged app directory: $SourceDir (run scripts/bundle-windows.ps1 first)"
}

$CargoToml = Get-Content -LiteralPath (Join-Path $RootDir 'Cargo.toml') -Raw
$VersionMatch = [regex]::Match($CargoToml, '(?m)^version\s*=\s*"([^"]+)"')
$Version = if ($VersionMatch.Success) { $VersionMatch.Groups[1].Value } else { '0.2.1' }

$Iscc = $null
$IsccCmd = Get-Command iscc -ErrorAction SilentlyContinue
if ($IsccCmd) {
    $Iscc = $IsccCmd.Source
} else {
    $Candidates = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe')
    )
    foreach ($candidate in $Candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            $Iscc = $candidate
            break
        }
    }
}

if (-not $Iscc) {
    throw 'Inno Setup 6 (ISCC.exe) was not found. Install Inno Setup 6 (e.g. choco install innosetup) and retry.'
}

$IssPath = Join-Path $RootDir 'packaging\windows\SoraotoSoundServer.iss'
$IconPath = Join-Path $RootDir 'crates\tray\assets\AppIcon.ico'
$LicensePath = Join-Path $RootDir 'LICENSE'

New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null

Write-Host "Building Windows installer (v$Version) with $Iscc..."
& $Iscc `
    "/DMyAppVersion=$Version" `
    "/DSourceDir=$SourceDir" `
    "/DOutputDir=$OutputDir" `
    "/DOutputBaseFilename=$OutputBaseFilename" `
    "/DAppIconFile=$IconPath" `
    "/DLicenseFile=$LicensePath" `
    $IssPath

if ($LASTEXITCODE -ne 0) {
    throw "ISCC.exe failed with exit code $LASTEXITCODE"
}

$SetupExe = Join-Path $OutputDir "$OutputBaseFilename.exe"
if (-not (Test-Path -LiteralPath $SetupExe -PathType Leaf)) {
    throw "Expected installer was not created: $SetupExe"
}

Write-Host "Done: $SetupExe"
