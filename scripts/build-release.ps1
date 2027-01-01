param(
    [switch]$StopRunning,
    [switch]$Fast,
    [switch]$Dev,
    [switch]$Check,
    [switch]$NoLto,
    [switch]$Timings,
    [switch]$Offline
)

# RustyStremio build wrapper.
#
# Profiles:
#   (default) release -> target/release/rusty-stremio.exe  (ThinLTO, stripped; ship/sign-off)
#   -Fast             -> target/fast/rusty-stremio.exe     (opt-level 1, no LTO, incremental)
#   -Dev              -> target/debug/rusty-stremio.exe    (incremental, line-table debug info)
#
# Helpers:
#   -Check   runs `cargo check` instead of linking an executable. Defaults to the
#            dev profile unless -Fast is passed; skips running-app and release-key checks.
#   -NoLto   sets CARGO_PROFILE_RELEASE_LTO=off for a quicker local release test
#            (not for distribution).
#   -Timings writes and prints Cargo's HTML build-timing report.
#
# 1. Prevents the Windows "Access is denied (os error 5)" failure that happens
#    when cargo tries to replace a running rusty-stremio.exe (except -Check).
# 2. Validates the optional Ed25519 updater public key before a release build.
# 3. Prints elapsed build time, executable size, and SHA-256 for release notes.
#
# Examples:
#   ./scripts/build-release.ps1 -StopRunning
#   ./scripts/build-release.ps1 -StopRunning -Offline
#   ./scripts/build-release.ps1 -Fast
#   ./scripts/build-release.ps1 -Dev
#   ./scripts/build-release.ps1 -Check
#   ./scripts/build-release.ps1 -NoLto -Timings

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if ($Fast -and $Dev) {
    throw 'Use either -Fast or -Dev, not both.'
}
if ($NoLto -and ($Fast -or $Dev -or $Check)) {
    throw '-NoLto only applies to the release build profile (do not combine it with -Fast, -Dev, or -Check).'
}

$buildProfile = if ($Fast) {
    'fast'
} elseif ($Dev) {
    'dev'
} else {
    'release'
}
# `cargo check` is normally a quick syntax/type check; use dev unless the
# caller explicitly asked for fast. Release checking is rarely useful locally.
if ($Check -and -not $Fast -and -not $Dev) {
    $buildProfile = 'dev'
}

$targetRelative = switch ($buildProfile) {
    'fast' { 'target/fast' }
    'dev' { 'target/debug' }
    default { 'target/release' }
}

function Show-TimingReport {
    if (-not $Timings) { return }
    $timingsDir = Join-Path $root 'target/cargo-timings'
    if (Test-Path $timingsDir) {
        $report = Get-ChildItem -Path $timingsDir -Filter 'cargo-timing-*.html' -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending |
            Select-Object -First 1
        if ($report) {
            Write-Host ("Timing report: {0}" -f $report.FullName)
            return
        }
    }
    Write-Host 'Timing report was requested, but no cargo-timing HTML file was found.'
}

if (-not $Check) {
    $running = @(Get-Process -Name 'rusty-stremio' -ErrorAction SilentlyContinue)
    if ($running.Count -gt 0) {
        if (-not $StopRunning) {
            $pids = ($running | ForEach-Object { $_.Id }) -join ', '
            throw "RustyStremio is running (PID $pids). Close it first or pass -StopRunning so the executable can be replaced."
        }
        foreach ($process in $running) {
            Write-Host "Closing running RustyStremio (PID $($process.Id))..."
            [void]$process.CloseMainWindow()
            if (-not $process.WaitForExit(15000)) {
                throw "RustyStremio PID $($process.Id) did not exit within 15 seconds; close it and retry."
            }
        }
    }
}

if ($buildProfile -eq 'release' -and -not $Check) {
    $key = $env:STREMIO_UPDATE_PUBLIC_KEY
    if ([string]::IsNullOrWhiteSpace($key)) {
        Write-Warning 'STREMIO_UPDATE_PUBLIC_KEY is not set. Release builds without it refuse signed auto-updates in production.'
    } elseif ($key.Trim() -notmatch '^[0-9a-fA-F]{64}$') {
        throw 'STREMIO_UPDATE_PUBLIC_KEY must be a 64-character hex Ed25519 public key.'
    }
}

$cargoArgs = @()
if ($Check) {
    $cargoArgs += 'check'
} else {
    $cargoArgs += 'build'
}
if ($Offline) { $cargoArgs += '--offline' }
$cargoArgs += '--locked'
switch ($buildProfile) {
    'release' { $cargoArgs += '--release' }
    'fast' { $cargoArgs += @('--profile', 'fast') }
    'dev' { }
}
$cargoArgs += @('-p', 'rusty-stremio', '--bin', 'rusty-stremio')
if ($Timings) { $cargoArgs += '--timings' }

if ($NoLto) {
    Write-Warning 'ThinLTO disabled via -NoLto. Do not use this binary for release distribution.'
}

$previousLto = $env:CARGO_PROFILE_RELEASE_LTO
if ($NoLto) {
    $env:CARGO_PROFILE_RELEASE_LTO = 'off'
}

Write-Host ("Profile: {0} -> {1}" -f $buildProfile, $targetRelative)
Write-Host ("Running: cargo " + ($cargoArgs -join ' '))
$stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
try {
    & cargo @cargoArgs
    $cargoExit = $LASTEXITCODE
} finally {
    if ($NoLto) {
        if ($null -eq $previousLto) {
            Remove-Item Env:CARGO_PROFILE_RELEASE_LTO -ErrorAction SilentlyContinue
        } else {
            $env:CARGO_PROFILE_RELEASE_LTO = $previousLto
        }
    }
}
$stopwatch.Stop()

if ($cargoExit -ne 0) {
    throw "cargo $($cargoArgs[0]) failed with exit code $cargoExit"
}

if ($Check) {
    Write-Host ("Check succeeded in {0:N1}s (profile: {1})" -f $stopwatch.Elapsed.TotalSeconds, $buildProfile)
    Show-TimingReport
    return
}

$exe = Join-Path $root "$targetRelative/rusty-stremio.exe"
if (-not (Test-Path $exe)) {
    throw "Expected executable was not produced: $exe"
}
$info = Get-Item $exe
$hash = (Get-FileHash -Path $exe -Algorithm SHA256).Hash.ToLowerInvariant()
Write-Host ("Build succeeded in {0:N1}s ({1:N1} min, profile: {2})" -f $stopwatch.Elapsed.TotalSeconds, $stopwatch.Elapsed.TotalMinutes, $buildProfile)
Write-Host ("Executable: {0}" -f $info.FullName)
Write-Host ("Size: {0:N0} bytes ({1:N1} MiB)" -f $info.Length, ($info.Length / 1MB))
Write-Host ("SHA-256: {0}" -f $hash)
Show-TimingReport
if ($buildProfile -eq 'release') {
    Write-Host 'Tip: release builds run ThinLTO and are for shipping/sign-off; use -Dev or -Fast when iterating on UI.'
}
