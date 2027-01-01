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
Write-Host 'Vendor patch markers verified.'
