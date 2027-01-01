$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$requiredMarkers = @(
    'vendor/i-slint-core/items/flickable.rs',
    'vendor/i-slint-core/animations/physics_simulation.rs'
)
foreach ($relative in $requiredMarkers) {
    $path = Join-Path $root $relative
    if (-not (Test-Path $path)) {
        throw "Missing vendored Slint file: $relative"
    }
    if (-not (Select-String -Path $path -SimpleMatch 'STREMIO-NATIVE PATCH' -Quiet)) {
        throw "Vendored Slint patch marker missing in $relative; re-apply vendor/i-slint-core/PATCHES.md"
    }
}
$requiredDocs = @(
    'vendor/i-slint-core/PATCHES.md'
)
foreach ($relative in $requiredDocs) {
    if (-not (Test-Path (Join-Path $root $relative))) {
        throw "Missing vendor maintenance notes: $relative"
    }
}
if (Test-Path (Join-Path $root 'vendor/stream-server')) {
    throw 'vendor/stream-server must not be reintroduced; use the pinned Git dependency instead.'
}
$cargoToml = Join-Path $root 'Cargo.toml'
$pinnedStreamServer = 'stream-server = { git = "https://github.com/m7kor/stream-server", rev = "f28f66f93a60364bb5a25a985fc0de7dd0516fd3"'
if (-not (Select-String -Path $cargoToml -SimpleMatch $pinnedStreamServer -Quiet)) {
    throw 'Cargo.toml must keep stream-server pinned to m7kor/stream-server rev f28f66f93a60364bb5a25a985fc0de7dd0516fd3.'
}
Write-Host 'Vendor patch markers and stream-server pin verified.'
