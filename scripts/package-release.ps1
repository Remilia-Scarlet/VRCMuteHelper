param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot
$prevRustFlags = $env:RUSTFLAGS
$prevEncodedRustFlags = $env:CARGO_ENCODED_RUSTFLAGS
try {
    # Resolve version from workspace Cargo.toml
    $cargoToml = Get-Content -Raw (Join-Path $RepoRoot "Cargo.toml")
    $version = "0.1.0"
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        $version = $Matches[1]
    }
    Write-Host "==> Target version: v$version" -ForegroundColor Cyan

    if (-not $SkipBuild) {
        # Strip local usernames and absolute paths from panic/debug strings
        $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
        $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE ".rustup" }
        $remapArgs = @(
            "--remap-path-prefix=$cargoHome=/cargo",
            "--remap-path-prefix=$rustupHome=/rustup",
            "--remap-path-prefix=$RepoRoot=/src"
        )
        if ($env:USERPROFILE) {
            $remapArgs += "--remap-path-prefix=$($env:USERPROFILE)=/user"
        }

        $sep = [char]0x1f
        $existingFlags = @()
        if (-not [string]::IsNullOrEmpty($prevEncodedRustFlags)) {
            $existingFlags = $prevEncodedRustFlags -split $sep
        } elseif (-not [string]::IsNullOrEmpty($prevRustFlags)) {
            $existingFlags = $prevRustFlags -split '\s+' | Where-Object { $_ }
        }
        $env:CARGO_ENCODED_RUSTFLAGS = (@($existingFlags) + $remapArgs) -join $sep

        Write-Host "==> Building VRCMuteHelper (release, path-remapped)..." -ForegroundColor Cyan
        cargo build --release -p vrc-app
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    }

    $exePath = Join-Path $RepoRoot "target\release\VRCMuteHelper.exe"
    if (-not (Test-Path $exePath)) {
        throw "Release binary not found at $exePath"
    }

    $distRoot = Join-Path $RepoRoot "dist"
    $stageDir = Join-Path $distRoot "VRCMuteHelper"
    $stageOpenVr = Join-Path $stageDir "assets\openvr"
    $zipPath = Join-Path $distRoot ("VRCMuteHelper-v{0}-win64.zip" -f $version)

    if (Test-Path $stageDir) {
        Remove-Item -Recurse -Force $stageDir
    }
    if (Test-Path $zipPath) {
        Remove-Item -Force $zipPath
    }

    New-Item -ItemType Directory -Force -Path $stageOpenVr | Out-Null

    Copy-Item $exePath (Join-Path $stageDir "VRCMuteHelper.exe")

    # Include project license and generated third-party license notices
    $licensePath = Join-Path $RepoRoot "LICENSE"
    if (-not (Test-Path $licensePath)) {
        throw "Missing project LICENSE file: $licensePath"
    }
    Copy-Item $licensePath (Join-Path $stageDir "LICENSE")

    $genLicensesScript = Join-Path $PSScriptRoot "generate-third-party-licenses.ps1"
    if (-not (Test-Path $genLicensesScript)) {
        throw "Missing license generator script: $genLicensesScript"
    }
    Write-Host "==> Generating THIRD_PARTY_LICENSES.txt..." -ForegroundColor Cyan
    & $genLicensesScript -OutputPath (Join-Path $stageDir "THIRD_PARTY_LICENSES.txt")
    if ($LASTEXITCODE -ne 0) {
        throw "generate-third-party-licenses.ps1 failed with exit code $LASTEXITCODE"
    }

    $openvrFiles = @(
        "actions.json",
        "default_bindings_oculus_touch.json",
        "default_bindings_knuckles.json",
        "vrcmutehelper.vrmanifest"
    )
    foreach ($f in $openvrFiles) {
        $src = Join-Path $RepoRoot ("assets\openvr\{0}" -f $f)
        if (-not (Test-Path $src)) {
            throw "Missing required OpenVR asset: $src"
        }
        Copy-Item $src (Join-Path $stageOpenVr $f)
    }

    Write-Host "==> Creating zip archive: $zipPath" -ForegroundColor Cyan
    Compress-Archive -Path $stageDir -DestinationPath $zipPath -CompressionLevel Optimal

    $sizeMb = [Math]::Round((Get-Item $zipPath).Length / 1MB, 2)
    Write-Host "==> Done! Packaged $zipPath ($sizeMb MB)" -ForegroundColor Green
} finally {
    $env:RUSTFLAGS = $prevRustFlags
    $env:CARGO_ENCODED_RUSTFLAGS = $prevEncodedRustFlags
    Pop-Location
}
