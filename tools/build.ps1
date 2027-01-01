# Meowody build helper (Windows x64, PowerShell 5.1+ / PowerShell 7+).
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -Gate
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -Clean
#
# Options:
#   -Clean  Remove Cargo build artifacts before building.
#   -Gate   Run formatting check, clippy (warnings as errors) and unit tests
#           before the release build.
#
# After the release build, tools\collect-licenses.ps1 collects third-party
# LICENSE/NOTICE files into target\third-party-licenses for the installer.
#
# The script locates cargo.exe in PATH. If link.exe from MSVC is not already
# available, it looks for Visual Studio's vcvars64.bat and imports the MSVC /
# Windows SDK environment. You can also run it from a Visual Studio Developer
# PowerShell prompt.

param(
    [switch]$Clean,
    [switch]$Gate
)

# Keep going after native command stderr so cargo progress does not abort the
# script; every step's exit code is checked explicitly below.
$ErrorActionPreference = 'Continue'
$Root = Split-Path -Parent $PSScriptRoot

function Invoke-ToolStep {
    param(
        [string]$Name,
        [string[]]$Arguments
    )

    Write-Host ''
    Write-Host ("=== {0} ===" -f $Name) -ForegroundColor Cyan
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    & $Cargo @Arguments 2>&1 | ForEach-Object { Write-Host "$_" }
    $rc = $LASTEXITCODE
    $watch.Stop()
    $seconds = [math]::Round($watch.Elapsed.TotalSeconds, 1)
    if ($rc -eq 0) {
        Write-Host ("[OK] {0} ({1}s)" -f $Name, $seconds) -ForegroundColor Green
    } else {
        Write-Host ("[FAIL] {0} (exit {1}, {2}s)" -f $Name, $rc, $seconds) -ForegroundColor Red
    }
    return $rc
}

Push-Location $Root
try {
    # Keep linker/cargo temporary files inside the ignored build directory.
    $LocalTemp = Join-Path $Root 'target\tmp'
    if (-not (Test-Path -LiteralPath $LocalTemp)) {
        New-Item -ItemType Directory -Path $LocalTemp -Force | Out-Null
    }
    $env:TMP = $LocalTemp
    $env:TEMP = $LocalTemp

    $cargoCommand = Get-Command cargo.exe -ErrorAction SilentlyContinue
    if (-not $cargoCommand) {
        $cargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
    }
    if (-not $cargoCommand) {
        Write-Host '[ERROR] cargo was not found in PATH. Install Rust from https://rustup.rs/ first.' -ForegroundColor Red
        exit 1
    }
    $Cargo = $cargoCommand.Source

    Write-Host ("Repository: {0}" -f $Root)
    Write-Host ("Cargo:      {0}" -f $Cargo)

    $msvcLink = Get-Command link.exe -ErrorAction SilentlyContinue | Where-Object { $_.Source -like '*\MSVC\*' } | Select-Object -First 1
    if (-not $msvcLink) {
        $vcvarsCandidates = @()
        if ($env:VSINSTALLDIR) {
            $vcvarsCandidates += (Join-Path $env:VSINSTALLDIR 'VC\Auxiliary\Build\vcvars64.bat')
        }
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        if (Test-Path -LiteralPath $vswhere) {
            $vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
            if ($vsPath) {
                $vcvarsCandidates += (Join-Path $vsPath 'VC\Auxiliary\Build\vcvars64.bat')
            }
        }
        $vcvarsCandidates += @(
            'C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files\Microsoft Visual Studio\2022\Professional\VC\Auxiliary\Build\vcvars64.bat',
            'C:\Program Files\Microsoft Visual Studio\2022\Enterprise\VC\Auxiliary\Build\vcvars64.bat'
        )
        $vcvars = $vcvarsCandidates | Where-Object { $_ -and (Test-Path -LiteralPath $_) } | Select-Object -First 1
        if ($vcvars) {
            Write-Host ("MSVC setup: {0}" -f $vcvars)
            $envLines = & cmd.exe /c ('"' + $vcvars + '" >nul 2>&1 && set')
            foreach ($line in $envLines) {
                if ($line -match '^([^=]+)=(.*)$') {
                    [Environment]::SetEnvironmentVariable($matches[1], $matches[2], 'Process')
                }
            }
        } else {
            Write-Host '[WARN] MSVC vcvars64.bat was not found. Install Visual Studio 2022 C++ build tools or run from a Developer PowerShell prompt.' -ForegroundColor Yellow
        }
    }

    $failed = @()

    if ($Clean) {
        $rc = Invoke-ToolStep -Name 'cargo clean' -Arguments @('clean')
        if ($rc -ne 0) { $failed += 'clean' }
    }

    if ($Gate) {
        $rc = Invoke-ToolStep -Name 'cargo fmt --check' -Arguments @('fmt', '--all', '--', '--check')
        if ($rc -ne 0) { $failed += 'fmt' }

        $rc = Invoke-ToolStep -Name 'cargo clippy' -Arguments @('clippy', '--workspace', '--all-targets', '--', '-D', 'warnings')
        if ($rc -ne 0) { $failed += 'clippy' }

        $rc = Invoke-ToolStep -Name 'cargo test' -Arguments @('test', '--workspace')
        if ($rc -ne 0) { $failed += 'test' }
    }

    $rc = Invoke-ToolStep -Name 'cargo build --release' -Arguments @('build', '--release', '--workspace')
    if ($rc -ne 0) { $failed += 'build' }

    $collector = Join-Path $PSScriptRoot 'collect-licenses.ps1'
    Write-Host ''
    Write-Host '=== collect third-party licenses ===' -ForegroundColor Cyan
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $collector -CargoPath $Cargo
    if ($LASTEXITCODE -ne 0) { $failed += 'licenses' }

    $exe = Join-Path $Root 'target\release\meowody.exe'
    $releaseDir = Join-Path $Root 'target\release'
    $pdb = Join-Path $Root 'target\release\meowody.pdb'

    Write-Host ''
    if (Test-Path -LiteralPath $exe) {
        $exeItem = Get-Item -LiteralPath $exe
        $sizeMb = [math]::Round($exeItem.Length / 1MB, 2)
        Write-Host ("Artifact: {0} ({1} MB, {2})" -f $exeItem.FullName, $sizeMb, $exeItem.LastWriteTime)
        if (Test-Path -LiteralPath $pdb) {
            Write-Host ("Symbols:  {0}" -f $pdb)
        }
        Write-Host ("Release:  {0}" -f $releaseDir)
    } else {
        Write-Host ("[WARN] Artifact not found: {0}" -f $exe) -ForegroundColor Yellow
        $failed += 'binary-missing'
    }

    Write-Host ''
    if ($failed.Count -eq 0) {
        Write-Host 'ALL GREEN' -ForegroundColor Green
        exit 0
    } else {
        Write-Host ("FAILED: {0}" -f ($failed -join ', ')) -ForegroundColor Red
        exit 1
    }
}
finally {
    Pop-Location
}
