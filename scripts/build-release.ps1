param(
    [switch]$StopRunning,
    [switch]$Fast,
    [switch]$Offline
)

# RustyStremio release build wrapper.
#
# 1. Prevents the Windows "Access is denied (os error 5)" failure that happens
#    when cargo tries to replace a running rusty-stremio.exe.
# 2. Validates the optional Ed25519 updater public key before a release build.
# 3. Prints elapsed build time, executable size, and SHA-256 for release notes.
#
# Examples:
#   ./scripts/build-release.ps1 -StopRunning
#   ./scripts/build-release.ps1 -Fast
#   ./scripts/build-release.ps1 -StopRunning -Offline

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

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

if (-not $Fast) {
    $key = $env:STREMIO_UPDATE_PUBLIC_KEY
    if ([string]::IsNullOrWhiteSpace($key)) {
        Write-Warning 'STREMIO_UPDATE_PUBLIC_KEY is not set. Release builds without it refuse signed auto-updates in production.'
    } elseif ($key.Trim() -notmatch '^[0-9a-fA-F]{64}$') {
        throw 'STREMIO_UPDATE_PUBLIC_KEY must be a 64-character hex Ed25519 public key.'
    }
}

$cargoArgs = @('build')
if ($Offline) { $cargoArgs += '--offline' }
$cargoArgs += @('--locked')
if ($Fast) {
    $cargoArgs += @('--profile', 'fast')
} else {
    $cargoArgs += '--release'
}
$cargoArgs += @('-p', 'rusty-stremio', '--bin', 'rusty-stremio')

Write-Host ("Running: cargo " + ($cargoArgs -join ' '))
$stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) {
    throw "cargo build failed with exit code $LASTEXITCODE"
}
$stopwatch.Stop()

$exe = if ($Fast) {
    Join-Path $root 'target/fast/rusty-stremio.exe'
} else {
    Join-Path $root 'target/release/rusty-stremio.exe'
}
if (-not (Test-Path $exe)) {
    throw "Expected executable was not produced: $exe"
}
$info = Get-Item $exe
$hash = (Get-FileHash -Path $exe -Algorithm SHA256).Hash.ToLowerInvariant()
Write-Host ("Build succeeded in {0:N1}s" -f $stopwatch.Elapsed.TotalSeconds)
Write-Host ("Executable: {0}" -f $info.FullName)
Write-Host ("Size: {0:N0} bytes ({1:N1} MiB)" -f $info.Length, ($info.Length / 1MB))
Write-Host ("SHA-256: {0}" -f $hash)
