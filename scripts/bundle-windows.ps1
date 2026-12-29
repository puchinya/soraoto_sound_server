param(
    [switch]$SkipBuild,
    [switch]$SkipArchive,
    [switch]$CreateInstaller,
    [string]$OutputDir = "",
    [string]$ArchivePath = ""
)

$ErrorActionPreference = 'Stop'

$RootDir = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path $RootDir 'target\release'
} else {
    $OutputDir = [IO.Path]::GetFullPath($OutputDir)
}
if ([string]::IsNullOrWhiteSpace($ArchivePath)) {
    $ArchivePath = Join-Path $OutputDir 'SoraotoSoundServer-windows-x64.zip'
} else {
    $ArchivePath = [IO.Path]::GetFullPath($ArchivePath)
}

if (-not $SkipBuild) {
    . (Join-Path $PSScriptRoot 'restore-winui3.ps1')
    Write-Host 'Building Windows release binaries...'
    & cargo build --release --locked --manifest-path (Join-Path $RootDir 'Cargo.toml') `
        -p tray --bin soraoto-sound-server-tray `
        -p server --bin soraoto-sound-server `
        -p voicevox --bin soraoto-voicevox `
        -p soraoto-vst3 --bin soraoto-vst3
    if ($LASTEXITCODE -ne 0) {
        throw 'cargo build failed'
    }
}

$StageDir = Join-Path $OutputDir 'SoraotoSoundServer'
if (Test-Path -LiteralPath $StageDir) {
    Remove-Item -LiteralPath $StageDir -Recurse -Force
}
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

$CopyMap = @(
    @{ Source = (Join-Path $OutputDir 'soraoto-sound-server-tray.exe'); Dest = 'SoraotoSoundServer.exe' },
    @{ Source = (Join-Path $OutputDir 'soraoto-sound-server.exe'); Dest = 'soraoto-sound-server.exe' },
    @{ Source = (Join-Path $OutputDir 'soraoto-voicevox.exe'); Dest = 'soraoto-voicevox.exe' },
    @{ Source = (Join-Path $OutputDir 'soraoto-vst3.exe'); Dest = 'soraoto-vst3.exe' },
    @{ Source = (Join-Path $OutputDir 'Microsoft.Graphics.Canvas.dll'); Dest = 'Microsoft.Graphics.Canvas.dll' },
    @{ Source = (Join-Path $OutputDir 'Microsoft.WindowsAppRuntime.Bootstrap.dll'); Dest = 'Microsoft.WindowsAppRuntime.Bootstrap.dll' },
    @{ Source = (Join-Path $OutputDir 'resources.pri'); Dest = 'resources.pri' },
    @{ Source = (Join-Path $OutputDir 'Elwindui.WinUI3.Accessibility.winmd'); Dest = 'Elwindui.WinUI3.Accessibility.winmd' },
    @{ Source = (Join-Path $RootDir 'LICENSE'); Dest = 'LICENSE.txt' },
    @{ Source = (Join-Path $RootDir 'THIRD_PARTY_LICENSES.txt'); Dest = 'THIRD_PARTY_LICENSES.txt' },
    # Keep the version aligned with restore-winui3.ps1.
    @{ Source = (Join-Path $RootDir '.nuget\packages\microsoft.windowsappsdk\1.8.260209005\license.txt'); Dest = 'WindowsAppSDK.txt' }
)

foreach ($item in $CopyMap) {
    if (-not (Test-Path -LiteralPath $item.Source -PathType Leaf)) {
        throw "Missing required bundle file: $($item.Source)"
    }
    Copy-Item -LiteralPath $item.Source -Destination (Join-Path $StageDir $item.Dest) -Force
}

if (-not $SkipArchive) {
    $ArchiveParent = Split-Path -Parent $ArchivePath
    if (-not [string]::IsNullOrWhiteSpace($ArchiveParent)) {
        New-Item -ItemType Directory -Path $ArchiveParent -Force | Out-Null
    }
    if (Test-Path -LiteralPath $ArchivePath) {
        Remove-Item -LiteralPath $ArchivePath -Force
    }

    Write-Host "Creating archive: $ArchivePath..."
    Compress-Archive -Path $StageDir -DestinationPath $ArchivePath -CompressionLevel Optimal
    Write-Host "Done: $ArchivePath"
} else {
    Write-Host "Staged directory ready: $StageDir"
}

if ($CreateInstaller) {
    & (Join-Path $PSScriptRoot 'create-installer-windows.ps1') -SourceDir $StageDir -OutputDir $OutputDir
}
