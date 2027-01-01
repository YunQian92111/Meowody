#requires -Version 5.1
# Collect third-party license/notice files shipped in Cargo registry crates.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\collect-licenses.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\collect-licenses.ps1 -OutputDir target\third-party-licenses
#
# The script reads `cargo metadata`, copies each registry dependency's root-level
# LICENSE/LICENCE/NOTICE/COPYING/COPYRIGHT/UNLICENSE files into
# `<OutputDir>\<crate>-<version>\`, and writes `INDEX.md` describing the result.
# Cargo packages that do not ship a standalone license file are recorded in the
# index; their declared SPDX licenses are covered by the canonical texts under
# the repository's `LICENSES\` directory.

param(
    [string]$OutputDir,
    [string]$CargoPath
)

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path $Root 'target\third-party-licenses'
} elseif (-not [System.IO.Path]::IsPathRooted($OutputDir)) {
    $OutputDir = Join-Path $Root $OutputDir
}

try {
    if ([string]::IsNullOrWhiteSpace($CargoPath)) {
        $cargoCommand = Get-Command cargo.exe -ErrorAction SilentlyContinue
        if (-not $cargoCommand) {
            $cargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
        }
        if (-not $cargoCommand) {
            throw 'cargo was not found in PATH.'
        }
        $CargoPath = $cargoCommand.Source
    }

    Push-Location $Root
    try {
        # Do not pass --offline: cargo metadata may need to fetch crates that are
        # in Cargo.lock but were not built for the current target (for example
        # platform-specific dependencies). This keeps the index complete.
        $metaLines = & $CargoPath metadata --locked --format-version 1 2>$null
        if ($LASTEXITCODE -ne 0) {
            throw "cargo metadata failed with exit code $LASTEXITCODE."
        }
        $metadata = (($metaLines | Out-String) | ConvertFrom-Json)
    } finally {
        Pop-Location
    }

    $packages = @($metadata.packages |
        Where-Object { $_.source -and $_.source -like 'registry+*' } |
        Sort-Object name, version)

    if ($packages.Count -eq 0) {
        throw 'cargo metadata returned no registry dependencies.'
    }

    if (Test-Path -LiteralPath $OutputDir) {
        Remove-Item -LiteralPath $OutputDir -Recurse -Force
    }
    New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null

    $licensePattern = '^(LICENSE|LICENCE|NOTICE|COPYING|COPYRIGHT|UNLICENSE)([._-].*)?$'
    $totalFiles = 0
    $missing = New-Object System.Collections.Generic.List[object]
    $entries = New-Object System.Collections.Generic.List[object]

    foreach ($package in $packages) {
        $sourceDir = Split-Path -Parent $package.manifest_path
        $files = New-Object System.Collections.Generic.List[System.IO.FileInfo]
        $seenPaths = @{}

        if (Test-Path -LiteralPath $sourceDir) {
            Get-ChildItem -LiteralPath $sourceDir -File -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -match $licensePattern } |
                Sort-Object Name |
                ForEach-Object {
                    $files.Add($_)
                    $seenPaths[$_.FullName] = $true
                }
        }

        if ($package.license_file) {
            $licenseFile = Join-Path $sourceDir ([string]$package.license_file)
            if ((Test-Path -LiteralPath $licenseFile -PathType Leaf) -and (-not $seenPaths.ContainsKey($licenseFile))) {
                $files.Add((Get-Item -LiteralPath $licenseFile))
            }
        }

        $folderName = '{0}-{1}' -f $package.name, $package.version
        $copied = New-Object System.Collections.Generic.List[string]
        if ($files.Count -gt 0) {
            $packageDir = Join-Path $OutputDir $folderName
            New-Item -ItemType Directory -Path $packageDir -Force | Out-Null
            foreach ($file in ($files | Sort-Object Name)) {
                Copy-Item -LiteralPath $file.FullName -Destination (Join-Path $packageDir $file.Name) -Force
                $copied.Add(($folderName + '/' + $file.Name))
                $totalFiles++
            }
        } else {
            $missing.Add($package)
        }

        $entries.Add([pscustomobject]@{
            Name    = [string]$package.name
            Version = [string]$package.version
            License = if ([string]::IsNullOrWhiteSpace($package.license)) { '（未声明）' } else { [string]$package.license }
            Files   = $copied
        })
    }

    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $indexPath = Join-Path $OutputDir 'INDEX.md'
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('# Meowody 第三方依赖许可证文件索引')
    $lines.Add('')
    $lines.Add('本文件由 `tools/collect-licenses.ps1` 在构建时自动生成，请勿手工编辑。')
    $lines.Add('')
    $lines.Add(('- 依赖数量：{0} 个 Cargo registry 包（按 `Cargo.lock` 解析）' -f $packages.Count))
    $lines.Add(('- 已收集许可证/声明文件：{0} 个文件' -f $totalFiles))
    $lines.Add(('- 包内未随附独立许可证/声明文件的依赖：{0} 个' -f $missing.Count))
    $lines.Add('- 每个目录名为 `<crate>-<version>`，文件保持依赖源码包中的原文件名。')
    $lines.Add('- 未随附独立文件的依赖，按各自 `Cargo.toml` 声明的 SPDX 许可证使用；对应的标准许可证全文见仓库 `LICENSES/` 目录（安装版位于 `LICENSES/`，本索引位于 `THIRD-PARTY-LICENSES/`）。')
    $lines.Add('- 构建/版权说明：见仓库根目录 `THIRD-PARTY-NOTICES.md`、`COPYRIGHT` 与 `LICENSE`。')
    $lines.Add('')
    $lines.Add('## 依赖清单')
    $lines.Add('')
    $lines.Add('| 组件 | 版本 | 许可证（SPDX） | 收集到的文件 |')
    $lines.Add('| --- | --- | --- | --- |')
    foreach ($entry in $entries) {
        if ($entry.Files.Count -gt 0) {
            $fileCell = ($entry.Files | ForEach-Object { '`' + $_ + '`' }) -join '<br>'
        } else {
            $fileCell = '（包内未随附独立文件；见 `LICENSES/`）'
        }
        $lines.Add(('| `{0}` | {1} | {2} | {3} |' -f $entry.Name, $entry.Version, $entry.License, $fileCell))
    }

    $lines.Add('')
    $lines.Add('## 未随附独立 LICENSE / NOTICE 文件的依赖')
    $lines.Add('')
    if ($missing.Count -eq 0) {
        $lines.Add('无。')
    } else {
        foreach ($package in $missing) {
            $declared = if ([string]::IsNullOrWhiteSpace($package.license)) { '（未声明）' } else { [string]$package.license }
            $lines.Add(('- `{0}` {1} — 声明许可：{2}' -f $package.name, $package.version, $declared))
        }
    }
    $lines.Add('')

    [System.IO.File]::WriteAllText($indexPath, (($lines -join "`n") + "`n"), $utf8NoBom)

    Write-Host ("Third-party licenses: {0} packages, {1} files, {2} packages without standalone license/notice files" -f $packages.Count, $totalFiles, $missing.Count)
    Write-Host ("License bundle: {0}" -f $OutputDir)
    Write-Host ("Index:          {0}" -f $indexPath)
} catch {
    Write-Host ('[ERROR] collect-licenses: ' + $_.Exception.Message) -ForegroundColor Red
    exit 1
}
