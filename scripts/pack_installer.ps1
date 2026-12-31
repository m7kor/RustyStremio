param(
    [Parameter(Mandatory = $true)][string]$InstallerExe,
    [Parameter(Mandatory = $true)][string]$PayloadDir,
    [Parameter(Mandatory = $true)][string]$OutputExe
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem

$installerPath = (Resolve-Path -LiteralPath $InstallerExe).Path
$payloadSource = (Resolve-Path -LiteralPath $PayloadDir).Path
$outputPath = [System.IO.Path]::GetFullPath($OutputExe)
$outputDir = Split-Path -Parent $outputPath
if ($outputDir -and -not (Test-Path -LiteralPath $outputDir)) {
    New-Item -ItemType Directory -Force -Path $outputDir | Out-Null
}

$tempZip = Join-Path ([System.IO.Path]::GetTempPath()) ("rusty-stremio-payload-" + [Guid]::NewGuid().ToString('N') + ".zip")
try {
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $payloadSource,
        $tempZip,
        [System.IO.Compression.CompressionLevel]::Optimal,
        $false
    )
    $payloadLength = [uint64](Get-Item -LiteralPath $tempZip).Length
    if ($payloadLength -eq 0) {
        throw "Payload archive is empty"
    }

    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $payloadStream = [System.IO.File]::OpenRead($tempZip)
        try {
            $payloadHash = $sha.ComputeHash($payloadStream)
        } finally {
            $payloadStream.Dispose()
        }
    } finally {
        $sha.Dispose()
    }

    Copy-Item -LiteralPath $installerPath -Destination $outputPath -Force
    $outputStream = [System.IO.File]::Open(
        $outputPath,
        [System.IO.FileMode]::Append,
        [System.IO.FileAccess]::Write
    )
    try {
        $sourceStream = [System.IO.File]::OpenRead($tempZip)
        try {
            $sourceStream.CopyTo($outputStream)
        } finally {
            $sourceStream.Dispose()
        }
        $footer = New-Object byte[] 48
        [System.Text.Encoding]::ASCII.GetBytes("STMIOINS").CopyTo($footer, 0)
        [System.BitConverter]::GetBytes([uint64]$payloadLength).CopyTo($footer, 8)
        $payloadHash.CopyTo($footer, 16)
        $outputStream.Write($footer, 0, 48)
        $outputStream.Flush()
    } finally {
        $outputStream.Dispose()
    }

    $totalLength = (Get-Item -LiteralPath $outputPath).Length
    Write-Host ("Created {0} ({1:N0} bytes: installer {2:N0} + payload {3:N0} + 48-byte footer)" -f `
        $outputPath, $totalLength, (Get-Item -LiteralPath $installerPath).Length, $payloadLength)
} finally {
    if (Test-Path -LiteralPath $tempZip) {
        Remove-Item -LiteralPath $tempZip -Force -ErrorAction SilentlyContinue
    }
}
