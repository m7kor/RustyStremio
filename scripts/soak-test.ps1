param(
    [string]$ExePath = (Join-Path $PSScriptRoot '..\target\release\rusty-stremio.exe'),
    [string]$DataDir = "",
    [int]$DurationMinutes = 120,
    [int]$SampleSeconds = 10,
    [string]$OutputPath = ""
)

# RustyStremio process-tree soak test.
#
# Launches the app in an isolated data directory, samples every process in the
# tree (main app + crash reporter + helpers) and records working set, private
# bytes, CPU deltas, threads and handles as JSON Lines. Use it for the two-hour
# MPV session, the RustySubs open/close loop, or startup validation. Close any
# already-running RustyStremio instance first because the app enforces a
# single instance.

$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path $ExePath).Path
if (-not $DataDir) {
    $DataDir = Join-Path $env:TEMP ("rustystremio-soak-" + (Get-Date -Format 'yyyyMMdd-HHmmss'))
}
$DataDir = [System.IO.Path]::GetFullPath($DataDir)
New-Item -ItemType Directory -Force -Path $DataDir | Out-Null
if (-not $OutputPath) {
    $OutputPath = Join-Path $DataDir 'soak-metrics.jsonl'
}

$psi = [System.Diagnostics.ProcessStartInfo]::new()
$psi.FileName = $exe
$psi.UseShellExecute = $false
$psi.Environment['RUSTYSTREMIO_DATA_DIR'] = $DataDir
$startedAt = Get-Date
$rootProcess = [System.Diagnostics.Process]::Start($psi)
Write-Host "Started PID $($rootProcess.Id) with data dir $DataDir"
Write-Host "Recording $OutputPath for $DurationMinutes minute(s), sample every $SampleSeconds s"
Write-Host "Close RustyStremio normally (or press Ctrl+C) to stop early."

$processorCount = [Environment]::ProcessorCount
$deadline = $startedAt.AddMinutes($DurationMinutes)
$previousCpu = @{}
$previousSampleAt = $null
$summary = [ordered]@{
    startedAt = $startedAt.ToString('o')
    exe = $exe
    dataDir = $DataDir
    durationMinutes = $DurationMinutes
    sampleSeconds = $SampleSeconds
    samples = 0
    peakWorkingSetBytes = 0
    peakPrivateBytes = 0
    peakThreads = 0
    peakHandles = 0
    lastWorkingSetBytes = 0
    exitCode = $null
}

function Get-ProcessTree {
    param([int]$RootPid)
    $processes = Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId, Name
    $ids = [System.Collections.Generic.HashSet[int]]::new()
    [void]$ids.Add($RootPid)
    $changed = $true
    while ($changed) {
        $changed = $false
        foreach ($process in $processes) {
            if ($ids.Contains([int]$process.ParentProcessId) -and -not $ids.Contains([int]$process.ProcessId)) {
                [void]$ids.Add([int]$process.ProcessId)
                $changed = $true
            }
        }
    }
    $result = @()
    foreach ($id in $ids) {
        $info = $processes | Where-Object { [int]$_.ProcessId -eq $id } | Select-Object -First 1
        $live = Get-Process -Id $id -ErrorAction SilentlyContinue
        if ($null -eq $live) { continue }
        $result += [pscustomobject]@{
            pid = $id
            name = if ($info) { $info.Name } else { $live.ProcessName }
            cpuSeconds = [double]$live.CPU
            workingSetBytes = [int64]$live.WorkingSet64
            privateBytes = [int64]$live.PrivateMemorySize64
            threads = [int]$live.Threads.Count
            handles = [int]$live.HandleCount
        }
    }
    return $result
}

try {
    while ((Get-Date) -lt $deadline) {
        if ($rootProcess.HasExited) { break }
        $now = Get-Date
        $elapsed = ($now - $startedAt).TotalSeconds
        $tree = Get-ProcessTree -RootPid $rootProcess.Id
        $deltaSeconds = if ($previousSampleAt) { ($now - $previousSampleAt).TotalSeconds } else { 0 }
        $entries = @()
        $totalCpuDelta = 0.0
        $totalWorkingSet = 0L
        $totalPrivate = 0L
        $totalThreads = 0
        $totalHandles = 0
        foreach ($process in $tree) {
            $previous = if ($previousCpu.ContainsKey($process.pid)) { $previousCpu[$process.pid] } else { $process.cpuSeconds }
            $cpuDelta = [Math]::Max(0.0, $process.cpuSeconds - $previous)
            $previousCpu[$process.pid] = $process.cpuSeconds
            $cpuPercent = if ($deltaSeconds -gt 0) { ($cpuDelta / $deltaSeconds) * 100.0 } else { 0.0 }
            $entries += [pscustomobject]@{
                pid = $process.pid
                name = $process.name
                workingSetBytes = $process.workingSetBytes
                privateBytes = $process.privateBytes
                cpuPercentOfOneCore = [Math]::Round($cpuPercent, 2)
                cpuPercentOfMachine = [Math]::Round($cpuPercent / $processorCount, 2)
                cpuSecondsTotal = $process.cpuSeconds
                threads = $process.threads
                handles = $process.handles
            }
            $totalCpuDelta += $cpuDelta
            $totalWorkingSet += $process.workingSetBytes
            $totalPrivate += $process.privateBytes
            $totalThreads += $process.threads
            $totalHandles += $process.handles
        }
        $record = [pscustomobject]@{
            timestamp = $now.ToString('o')
            elapsedSeconds = [Math]::Round($elapsed, 2)
            totalWorkingSetBytes = $totalWorkingSet
            totalPrivateBytes = $totalPrivate
            totalCpuPercentOfOneCore = if ($deltaSeconds -gt 0) { [Math]::Round(($totalCpuDelta / $deltaSeconds) * 100.0, 2) } else { 0.0 }
            totalCpuPercentOfMachine = if ($deltaSeconds -gt 0) { [Math]::Round(($totalCpuDelta / $deltaSeconds) * 100.0 / $processorCount, 2) } else { 0.0 }
            totalThreads = $totalThreads
            totalHandles = $totalHandles
            processes = $entries
        }
        Add-Content -Path $OutputPath -Value ($record | ConvertTo-Json -Depth 5 -Compress)
        $summary.samples += 1
        $summary.peakWorkingSetBytes = [Math]::Max($summary.peakWorkingSetBytes, $totalWorkingSet)
        $summary.peakPrivateBytes = [Math]::Max($summary.peakPrivateBytes, $totalPrivate)
        $summary.peakThreads = [Math]::Max($summary.peakThreads, $totalThreads)
        $summary.peakHandles = [Math]::Max($summary.peakHandles, $totalHandles)
        $summary.lastWorkingSetBytes = $totalWorkingSet
        $previousSampleAt = $now
        Start-Sleep -Seconds $SampleSeconds
    }
}
finally {
    if (-not $rootProcess.HasExited) {
        Write-Host "Requesting normal application shutdown..."
        [void]$rootProcess.CloseMainWindow()
        if (-not $rootProcess.WaitForExit(15000)) {
            Write-Host "Application did not exit within 15s; terminating the test process tree."
            & taskkill.exe /PID $rootProcess.Id /T /F 2>$null | Out-Null
        }
    }
    $summary.exitCode = if ($rootProcess.HasExited) { $rootProcess.ExitCode } else { $null }
    $summaryPath = [System.IO.Path]::ChangeExtension($OutputPath, '.summary.json')
    $summary | ConvertTo-Json -Depth 4 | Set-Content -Path $summaryPath
    Write-Host "Summary written to $summaryPath"
    Write-Host ("Samples: {0}; peak working set: {1:N1} MiB; peak private: {2:N1} MiB; peak threads: {3}; peak handles: {4}" -f `
        $summary.samples, ($summary.peakWorkingSetBytes / 1MB), ($summary.peakPrivateBytes / 1MB), $summary.peakThreads, $summary.peakHandles)
}
