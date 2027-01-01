<#
.SYNOPSIS
Flags `unsafe` blocks, `unsafe fn` declarations, `unsafe impl`s, and `unsafe extern`
blocks that lack a nearby `// SAFETY:` or `/// # Safety` justification.

.DESCRIPTION
By default this scans every Rust source file in the repository (excluding build
output and vendored trees) and reports findings without failing, so pre-existing
undocumented code elsewhere does not break CI. Pass `-Strict` to exit non-zero
when any finding remains, or narrow `-Paths` to enforce a clean scope.

Type aliases for foreign function pointers (for example
`type Fn = unsafe extern "C" fn(...)`) are not unsafe operations and are skipped.

.PARAMETER Paths
Files or directories to scan. Relative paths are resolved from the repository
root. Defaults to the whole repository.

.PARAMETER Strict
Exit with code 1 if any undocumented unsafe construct is found.

.EXAMPLE
pwsh scripts/check-unsafe-safety.ps1 -Strict -Paths playback-mpv/src,app/src/taskbar_media.rs,app/src/window_events.rs,app/src/window_style.rs,app/src/window_hooks.rs,app/src/fullscreen.rs,app/src/crash_handler.rs,app/src/lock_handler.rs,app/src/gpu_prewarm.rs,app/src/media_session.rs
#>
[CmdletBinding()]
param(
    [string[]]$Paths = @(),
    [switch]$Strict
)

$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

function Get-RustFiles {
    param([string[]]$InputPaths)
    if ($InputPaths.Count -eq 0) {
        $InputPaths = @($repoRoot)
    }
    $expandedPaths = foreach ($entry in $InputPaths) {
        $entry -split ',' | Where-Object { $_.Trim().Length -gt 0 }
    }
    $files = New-Object System.Collections.Generic.List[string]
    foreach ($rawPath in $expandedPaths) {
        $candidate = if ([System.IO.Path]::IsPathRooted($rawPath)) {
            $rawPath
        } else {
            Join-Path $repoRoot $rawPath
        }
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            if ($candidate -like '*.rs') {
                $files.Add((Resolve-Path -LiteralPath $candidate).Path)
            }
            continue
        }
        if (-not (Test-Path -LiteralPath $candidate -PathType Container)) {
            Write-Error "Path not found: $rawPath"
            continue
        }
        Get-ChildItem -LiteralPath $candidate -Recurse -Filter '*.rs' -File | Where-Object {
            $full = $_.FullName
            $full -notmatch '[\\/](target|vendor|node_modules|\.git)[\\/]'
        } | ForEach-Object { $files.Add($_.FullName) }
    }
    return $files | Sort-Object -Unique
}

function Get-CodePortion {
    param([string]$Line)
    # Drop line comments and simple quoted string contents so prose and string
    # literals are not mistaken for unsafe syntax.
    $code = $Line -replace '//.*$', ''
    $code = $code -replace '"(?:\\.|[^"\\])*"', '""'
    $code = $code -replace "'(?:\\.|[^'\\])'", "''"
    return $code
}

function Test-Justified {
    param(
        [string[]]$Lines,
        [int]$Index,
        [bool]$IsDeclaration
    )
    $required = if ($IsDeclaration) { '#\s*Safety' } else { 'SAFETY\s*:' }
    $lineComment = $Lines[$Index]
    if ($lineComment -match $required) {
        return $true
    }
    # A justification normally sits immediately above the expression, but a
    # multi-line call such as `let x =\n unsafe { ... }` may have one assignment
    # line between the comment and the `unsafe` keyword. Allow a small lookback
    # window and stop at blank lines.
    $lowest = [Math]::Max(0, $Index - 5)
    for ($cursor = $Index - 1; $cursor -ge $lowest; $cursor--) {
        $trimmed = $Lines[$cursor].Trim()
        if ($trimmed.Length -eq 0) {
            break
        }
        if ($trimmed.StartsWith('//') -and $trimmed -match $required) {
            return $true
        }
    }
    return $false
}

$totalFindings = 0
$totalUnsafe = 0
$files = Get-RustFiles -InputPaths $Paths

foreach ($file in $files) {
    $lines = Get-Content -LiteralPath $file
    $rootPrefix = $repoRoot.TrimEnd('\', '/') + [System.IO.Path]::DirectorySeparatorChar
    $relative = if ($file.StartsWith($rootPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
        $file.Substring($rootPrefix.Length)
    } else {
        $file
    }
    for ($i = 0; $i -lt $lines.Count; $i++) {
        $line = $lines[$i]
        $code = Get-CodePortion -Line $line
        if ($code -notmatch '\bunsafe\b') {
            continue
        }
        $trimmedCode = $code.Trim()
        if ($trimmedCode -match '^\s*(?:pub(?:\([^)]*\))?\s+)?type\s+\w+\s*=.*\bunsafe\b') {
            continue
        }
        # Continuation line of a multi-line function-pointer type alias, e.g.
        # `type SetOptionFn =\n unsafe extern "C" fn(...) -> c_int;`.
        if ($trimmedCode -match '^\s*unsafe\s+extern\s+"[^"]*"\s+fn\s*\([^)]*\)\s*(?:->[^;{]+)?;\s*$') {
            continue
        }
        $isDeclaration = $trimmedCode -match '^\s*(?:pub(?:\([^)]*\))?\s+)?unsafe\s+(?:extern\s+"[^"]*"\s+)?fn\b'
        $totalUnsafe++
        if (-not (Test-Justified -Lines $lines -Index $i -IsDeclaration $isDeclaration)) {
            $kind = if ($isDeclaration) { 'unsafe fn declaration (needs /// # Safety)' } else { 'unsafe operation (needs // SAFETY:)' }
            Write-Output ("{0}:{1}: {2}: {3}" -f $relative, ($i + 1), $kind, $line.Trim())
            $totalFindings++
        }
    }
}

Write-Output ("Summary: {0} unsafe construct(s) checked, {1} missing justification(s)." -f $totalUnsafe, $totalFindings)
if ($Strict -and $totalFindings -gt 0) {
    exit 1
}
exit 0
