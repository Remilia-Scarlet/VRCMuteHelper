param(
    [string]$OutputPath = "",
    [string]$Target = "x86_64-pc-windows-msvc"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($OutputPath)) {
    $OutputPath = Join-Path $RepoRoot "THIRD_PARTY_LICENSES.txt"
}

Push-Location $RepoRoot
try {
    $rawMeta = cargo metadata --offline --filter-platform $Target --format-version 1 2>$null
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($rawMeta)) {
        $rawMeta = cargo metadata --filter-platform $Target --format-version 1
        if ($LASTEXITCODE -ne 0) {
            throw "cargo metadata failed with exit code $LASTEXITCODE"
        }
    }
    $meta = $rawMeta | ConvertFrom-Json
} finally {
    Pop-Location
}

$external = $meta.packages |
    Where-Object { $null -ne $_.source } |
    Sort-Object name, version

$sb = [System.Text.StringBuilder]::new()
[void]$sb.AppendLine("VRCMuteHelper - Third-Party Licenses and Notices")
[void]$sb.AppendLine("================================================")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("This file lists the third-party Rust dependencies included in the")
[void]$sb.AppendLine("VRCMuteHelper release build for target: $Target")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("Project License:")
[void]$sb.AppendLine("  VRCMuteHelper's own code and documentation are licensed under")
[void]$sb.AppendLine("  MIT + NO CLAUDE License (MITNC-1.0), SPDX: LicenseRef-MITNC-1.0.")
[void]$sb.AppendLine("  See LICENSE for full terms. Third-party dependencies remain under")
[void]$sb.AppendLine("  their own respective licenses listed below.")
[void]$sb.AppendLine("")
$slintVersions = @(
    $external |
        Where-Object { $_.license -match 'LicenseRef-Slint-Royalty-free-2\.0' } |
        Select-Object -ExpandProperty version -Unique |
        Sort-Object
)
$slintVersionLabel = if ($slintVersions.Count -gt 0) { $slintVersions -join ", " } else { "unknown" }

[void]$sb.AppendLine("Important License Elections:")
[void]$sb.AppendLine("  - Slint crates ($slintVersionLabel): Licensed under the")
[void]$sb.AppendLine("    Slint Royalty-free Desktop, Mobile, and Web Applications License v2.0")
[void]$sb.AppendLine("    (LicenseRef-Slint-Royalty-free-2.0), NOT GPL-3.0-only.")
[void]$sb.AppendLine("  - option-ext (MPL-2.0): Unmodified upstream crate. Source code is")
[void]$sb.AppendLine("    available from its repository listed below.")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("Optional On-Demand Local Runtimes & Models (Not Bundled):")
[void]$sb.AppendLine("  The following third-party inference runtimes and model weights are")
[void]$sb.AppendLine("  downloaded on demand by the user from public upstream/mirror sources")
[void]$sb.AppendLine("  and remain governed solely by their own original licenses:")
[void]$sb.AppendLine("  - llama.cpp (ggml-org) | MIT | https://github.com/ggml-org/llama.cpp")
[void]$sb.AppendLine("  - sherpa-onnx (k2-fsa) | Apache-2.0 | https://github.com/k2-fsa/sherpa-onnx")
[void]$sb.AppendLine("  - SenseVoiceSmall by FunAudioLLM / FunASR, Alibaba Group | FunASR Model License v1.1 | https://github.com/FunAudioLLM/SenseVoice")
[void]$sb.AppendLine("  - Fun-ASR-Nano (FunAudioLLM / FunASR, Alibaba Group; includes Qwen3-0.6B) | Apache-2.0 | https://github.com/FunAudioLLM/Fun-ASR")
[void]$sb.AppendLine("  - Qwen3-ASR-1.7B (Qwen, Alibaba Group) | Apache-2.0 | https://github.com/QwenLM/Qwen3-ASR")
[void]$sb.AppendLine("  - Qwen3-1.7B (Qwen, Alibaba Group; GGUF quantization by Unsloth) | Apache-2.0 | https://huggingface.co/Qwen/Qwen3-1.7B")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("Total third-party crates: $($external.Count)")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("--------------------------------------------------------------------------------")
[void]$sb.AppendLine("DEPENDENCY INDEX")
[void]$sb.AppendLine("--------------------------------------------------------------------------------")

foreach ($pkg in $external) {
    $lic = if ($pkg.license) { $pkg.license } else { "SEE LICENSE FILE" }
    $elected = ""
    if ($lic -match 'LicenseRef-Slint-Royalty-free-2\.0') {
        $elected = " [elected: LicenseRef-Slint-Royalty-free-2.0]"
    }
    $repo = if ($pkg.repository) { $pkg.repository } else { "" }
    [void]$sb.AppendLine("- $($pkg.name) $($pkg.version) | $lic$elected" + ($(if ($repo) { " | $repo" } else { "" })))
}

[void]$sb.AppendLine("")
[void]$sb.AppendLine("--------------------------------------------------------------------------------")
[void]$sb.AppendLine("LICENSE TEXTS (DEDUPLICATED)")
[void]$sb.AppendLine("--------------------------------------------------------------------------------")

$licenseTextMap = @{} # sha256 -> @{ Text = ...; Crates = [List[string]]; FileNames = [List[string]] }
$missingLicenseCrates = New-Object System.Collections.Generic.List[string]

function Get-Sha256([string]$text) {
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($text)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        return [BitConverter]::ToString($sha.ComputeHash($bytes)).Replace("-", "").ToLowerInvariant()
    } finally {
        $sha.Dispose()
    }
}

foreach ($pkg in $external) {
    $crateDir = Split-Path -Parent $pkg.manifest_path
    $crateLabel = "$($pkg.name) $($pkg.version)"
    $isSlint = ($pkg.license -match 'LicenseRef-Slint-Royalty-free-2\.0')

    $files = @()
    if (Test-Path $crateDir) {
        if ($isSlint) {
            $slintFile = Join-Path $crateDir "LICENSES\LicenseRef-Slint-Royalty-free-2.0.md"
            if (Test-Path $slintFile) {
                $files = @(Get-Item $slintFile)
            }
        } else {
            $topFiles = Get-ChildItem -Path $crateDir -File -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -match '^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE|UNLICENSE)([.\-_].*)?$' -and $_.Name -notmatch '\.(pdf|png|svg)$' }
            $subDir = Join-Path $crateDir "LICENSES"
            $subFiles = @()
            if (Test-Path $subDir) {
                $subFiles = Get-ChildItem -Path $subDir -File -ErrorAction SilentlyContinue |
                    Where-Object { $_.Name -notmatch '\.(pdf|png|svg)$' }
            }
            $files = @($topFiles) + @($subFiles) | Sort-Object FullName -Unique
        }
    }

    if ($files.Count -eq 0) {
        if ($pkg.license_file) {
            $lf = Join-Path $crateDir $pkg.license_file
            if (Test-Path $lf) {
                $files = @(Get-Item $lf)
            }
        }
    }

    if ($files.Count -eq 0) {
        $missingLicenseCrates.Add("$crateLabel ($($pkg.license))")
        continue
    }

    foreach ($f in $files) {
        $text = [System.IO.File]::ReadAllText($f.FullName, [System.Text.Encoding]::UTF8).Trim()
        if ([string]::IsNullOrWhiteSpace($text)) {
            continue
        }
        $normalized = ($text -replace "`r`n", "`n").Trim()
        $hash = Get-Sha256 $normalized
        if (-not $licenseTextMap.ContainsKey($hash)) {
            $licenseTextMap[$hash] = @{
                Text      = $normalized
                Crates    = New-Object System.Collections.Generic.List[string]
                FileNames = New-Object System.Collections.Generic.List[string]
            }
        }
        $entry = $licenseTextMap[$hash]
        if (-not $entry.Crates.Contains($crateLabel)) {
            $entry.Crates.Add($crateLabel)
        }
        if (-not $entry.FileNames.Contains($f.Name)) {
            $entry.FileNames.Add($f.Name)
        }
    }
}

$idx = 0
$orderedEntries = $licenseTextMap.Values | Sort-Object { - $_.Crates.Count }, { $_.Crates[0] }
foreach ($entry in $orderedEntries) {
    $idx++
    $names = ($entry.FileNames | Sort-Object) -join ", "
    $crates = ($entry.Crates | Sort-Object) -join ", "
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine("================================================================================")
    [void]$sb.AppendLine("[$idx] $names")
    [void]$sb.AppendLine("Applies to ($($entry.Crates.Count)): $crates")
    [void]$sb.AppendLine("================================================================================")
    [void]$sb.AppendLine("")
    [void]$sb.AppendLine($entry.Text)
    [void]$sb.AppendLine("")
}

if ($missingLicenseCrates.Count -gt 0) {
    [void]$sb.AppendLine("================================================================================")
    [void]$sb.AppendLine("CRATES WITHOUT LOCAL LICENSE FILE (SEE SPDX EXPRESSION IN INDEX ABOVE)")
    [void]$sb.AppendLine("================================================================================")
    foreach ($m in $missingLicenseCrates) {
        [void]$sb.AppendLine("- $m")
    }
    [void]$sb.AppendLine("")
}

$outDir = Split-Path -Parent $OutputPath
if ($outDir -and -not (Test-Path $outDir)) {
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
}
[System.IO.File]::WriteAllText($OutputPath, $sb.ToString(), [System.Text.UTF8Encoding]::new($false))
Write-Host "Generated $OutputPath ($($external.Count) crates, $idx unique license texts, $($missingLicenseCrates.Count) crates without local file)" -ForegroundColor Green
