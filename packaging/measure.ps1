# SPDX-License-Identifier: AGPL-3.0-only
# Measure geminilink release binary sizes, idle memory/CPU, and Tailscale memory if running.

$ErrorActionPreference = 'Stop'

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$ReleaseDir = Join-Path $RepoRoot 'target\release'
$AppExe = Join-Path $ReleaseDir 'geminilink.exe'
$SetupExe = Join-Path $ReleaseDir 'geminilink-setup.exe'

if (-not (Test-Path -LiteralPath $AppExe -PathType Leaf)) {
    throw "Release binary not found: $AppExe"
}
if (-not (Test-Path -LiteralPath $SetupExe -PathType Leaf)) {
    throw "Installer binary not found: $SetupExe"
}

$AppInfo = Get-Item -LiteralPath $AppExe
$SetupInfo = Get-Item -LiteralPath $SetupExe
$AppMB = [math]::Round($AppInfo.Length / 1MB, 2)
$SetupMB = [math]::Round($SetupInfo.Length / 1MB, 2)

$IdleSeconds = 3
$CpuCount = [Environment]::ProcessorCount
if ($CpuCount -lt 1) {
    $CpuCount = 1
}

$Proc = $null
$WorkingSetMB = 0.0
$CpuSeconds = 0.0
$CpuPercent = 0.0

try {
    $StartClock = [System.Diagnostics.Stopwatch]::StartNew()
    $Proc = Start-Process -FilePath $AppExe -PassThru
    Start-Sleep -Seconds $IdleSeconds
    $Proc.Refresh()
    $StartClock.Stop()

    if (-not $Proc.HasExited) {
        $WorkingSetMB = [math]::Round($Proc.WorkingSet64 / 1MB, 2)
        $CpuSeconds = [math]::Round($Proc.TotalProcessorTime.TotalSeconds, 3)
        $Elapsed = [math]::Max($StartClock.Elapsed.TotalSeconds, 0.001)
        $CpuPercent = [math]::Round(($Proc.TotalProcessorTime.TotalSeconds / ($Elapsed * $CpuCount)) * 100.0, 2)
    } else {
        throw "geminilink.exe exited unexpectedly with code $($Proc.ExitCode) during idle measurement."
    }
} finally {
    if ($null -ne $Proc -and -not $Proc.HasExited) {
        $null = $Proc.CloseMainWindow()
        if (-not $Proc.WaitForExit(3000)) {
            Stop-Process -Id $Proc.Id -Force -ErrorAction SilentlyContinue
            $null = $Proc.WaitForExit(3000)
        }
    }
}

$TailscaleNames = @('tailscaled', 'tailscale-ipn', 'tailscale')
$TailscaleProcs = Get-Process -Name $TailscaleNames -ErrorAction SilentlyContinue
if ($TailscaleProcs) {
    $TailscaleBytes = ($TailscaleProcs | Measure-Object -Property WorkingSet64 -Sum).Sum
    $TailscaleMB = [math]::Round($TailscaleBytes / 1MB, 2)
    $TailscaleValue = "$TailscaleMB MB ($(($TailscaleProcs | Select-Object -ExpandProperty ProcessName -Unique) -join ', '))"
} else {
    $TailscaleValue = 'Not running'
}

Write-Output '| Metric | Value |'
Write-Output '| --- | --- |'
Write-Output "| geminilink.exe size | $($AppInfo.Length) bytes ($AppMB MB) |"
Write-Output "| geminilink-setup.exe size | $($SetupInfo.Length) bytes ($SetupMB MB) |"
Write-Output "| geminilink.exe idle working set (${IdleSeconds}s) | $WorkingSetMB MB |"
Write-Output "| geminilink.exe idle CPU time (${IdleSeconds}s) | $CpuSeconds s ($CpuPercent% across $CpuCount logical CPUs) |"
Write-Output "| Tailscale memory (if running) | $TailscaleValue |"
