# SPDX-License-Identifier: AGPL-3.0-only
# Build, stage, checksum, and verify the geminilink v0.1.1 Windows release bundle.

$ErrorActionPreference = 'Stop'

$Version = '0.1.1'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$DistDir = Join-Path $RepoRoot "dist\v$Version"
$ReleaseDir = Join-Path $RepoRoot 'target\release'
$DevShell = 'C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\Tools\Microsoft.VisualStudio.DevShell.dll'
$VsInstall = 'C:\Program Files\Microsoft Visual Studio\2022\Community'

if (-not (Test-Path -LiteralPath $DevShell)) {
    throw "Visual Studio DevShell module not found at: $DevShell"
}

Import-Module $DevShell
Enter-VsDevShell -VsInstallPath $VsInstall -SkipAutomaticLocation -DevCmdArguments '-arch=x64 -host_arch=x64' | Out-Null

$SdkUm = Join-Path $RepoRoot 'work\sdk\c\um\x64'
$SdkUcrt = Join-Path $RepoRoot 'work\sdk\c\ucrt\x64'
if ((Test-Path -LiteralPath $SdkUm) -and (Test-Path -LiteralPath $SdkUcrt)) {
    $env:LIB = "$env:LIB;$SdkUm;$SdkUcrt"
}

Push-Location $RepoRoot
try {
    & cargo build --release --offline -p geminilink --bin geminilink
    if ($LASTEXITCODE -ne 0) {
        throw "geminilink release build failed with exit code $LASTEXITCODE"
    }

    $env:GEMINILINK_EMBED_APP_EXE = Join-Path $ReleaseDir 'geminilink.exe'
    & cargo build --release --offline -p installer --bin geminilink-setup
    if ($LASTEXITCODE -ne 0) {
        throw "installer release build failed with exit code $LASTEXITCODE"
    }
} finally {
    Remove-Item Env:GEMINILINK_EMBED_APP_EXE -ErrorAction SilentlyContinue
    Pop-Location
}

$AppExePath = Join-Path $ReleaseDir 'geminilink.exe'
$SetupExePath = Join-Path $ReleaseDir 'geminilink-setup.exe'
if (-not (Test-Path -LiteralPath $AppExePath -PathType Leaf)) {
    throw "Built application binary missing: $AppExePath"
}
if (-not (Test-Path -LiteralPath $SetupExePath -PathType Leaf)) {
    throw "Built installer binary missing: $SetupExePath"
}
$AppExeLength = (Get-Item -LiteralPath $AppExePath).Length
$SetupExeLength = (Get-Item -LiteralPath $SetupExePath).Length
if ($SetupExeLength -le $AppExeLength) {
    throw "Installer binary ($SetupExeLength bytes) is not larger than geminilink.exe ($AppExeLength bytes); embedded payload may be missing."
}

if (Test-Path -LiteralPath $DistDir) {
    Remove-Item -LiteralPath $DistDir -Recurse -Force
}
New-Item -ItemType Directory -Path $DistDir -Force | Out-Null

$Artifacts = @(
    @{ Source = (Join-Path $ReleaseDir 'geminilink.exe'); Name = 'geminilink.exe' },
    @{ Source = (Join-Path $ReleaseDir 'geminilink-setup.exe'); Name = 'geminilink-setup.exe' },
    @{ Source = (Join-Path $RepoRoot 'LICENSE'); Name = 'LICENSE' },
    @{ Source = (Join-Path $RepoRoot 'NOTICE.txt'); Name = 'NOTICE.txt' },
    @{ Source = (Join-Path $RepoRoot 'README.md'); Name = 'README.md' }
)

foreach ($Item in $Artifacts) {
    if (-not (Test-Path -LiteralPath $Item.Source -PathType Leaf)) {
        throw "Required release artifact missing: $($Item.Source)"
    }
    Copy-Item -LiteralPath $Item.Source -Destination (Join-Path $DistDir $Item.Name) -Force
}

$ReleaseNotes = @'
# geminilink v0.1.1 release notes

Maintenance release for geminilink, a per-user Windows desktop application that connects Gemini Chat to local files, agent skills, PowerShell commands, background processes, and Git over an authenticated HTTPS MCP server.

## Changes in v0.1.1

- `geminilink-setup.exe` is now a single-file installer that bundles `geminilink.exe`, `LICENSE`, and `NOTICE.txt`. You can download and double-click `geminilink-setup.exe` alone without keeping other files in the same folder.
- Fixed Windows 8.3 short-path handling (for example `RUNNER~1`) when classifying folder and skill boundary escape attempts.

## Included files

Standalone files remain in the release alongside the single-file installer for portable use and verification.

- `geminilink-setup.exe`: self-contained per-user installer and uninstaller that does not ask for administrator permissions.
- `geminilink.exe`: standalone Windows application for portable use.
- `LICENSE`: GNU Affero General Public License v3.0 text.
- `NOTICE.txt`: license notice, source link, and third-party dependency list.
- `README.md`: installation, pairing, safety controls, recovery, and troubleshooting documentation.
- `SHA256SUMS.txt`: SHA-256 checksums for the release files.

## Source and license

Licensed under AGPL-3.0-only. Complete corresponding source code and build scripts: https://github.com/ejafee/geminilink
'@

$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$NotesPath = Join-Path $DistDir 'RELEASE_NOTES.md'
[System.IO.File]::WriteAllText($NotesPath, ($ReleaseNotes -replace "`r`n", "`n") + "`n", $Utf8NoBom)

$FilesToHash = @(
    'geminilink.exe',
    'geminilink-setup.exe',
    'LICENSE',
    'NOTICE.txt',
    'README.md',
    'RELEASE_NOTES.md'
)

$SumLines = New-Object System.Collections.Generic.List[string]
foreach ($Name in $FilesToHash) {
    $FilePath = Join-Path $DistDir $Name
    $Hash = (Get-FileHash -LiteralPath $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
    $SumLines.Add("$Hash  $Name")
}

$SumsPath = Join-Path $DistDir 'SHA256SUMS.txt'
[System.IO.File]::WriteAllText($SumsPath, (($SumLines -join "`n") + "`n"), $Utf8NoBom)

# Re-verify every entry recorded in SHA256SUMS.txt.
$RecordedLines = Get-Content -LiteralPath $SumsPath
if ($RecordedLines.Count -ne $FilesToHash.Count) {
    throw "SHA256SUMS.txt entry count mismatch."
}
foreach ($Line in $RecordedLines) {
    if ($Line -notmatch '^([0-9a-f]{64})  (.+)$') {
        throw "Malformed checksum line: $Line"
    }
    $ExpectedHash = $Matches[1]
    $FileName = $Matches[2]
    $Target = Join-Path $DistDir $FileName
    if (-not (Test-Path -LiteralPath $Target -PathType Leaf)) {
        throw "Checksum verification failed, missing file: $FileName"
    }
    $ActualHash = (Get-FileHash -LiteralPath $Target -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedHash) {
        throw "Checksum mismatch for $FileName. Expected $ExpectedHash, got $ActualHash."
    }
}

# Scan staged files for secrets, personal paths, or personal skill files.
$StagedFiles = Get-ChildItem -LiteralPath $DistDir -Recurse -Force -File
foreach ($File in $StagedFiles) {
    if ($File.Name -ieq '.env' -or $File.Name -like '.env.*') {
        throw "Forbidden environment file staged: $($File.Name)"
    }
    if ($File.Name -ieq 'SKILL.md') {
        throw "Forbidden skill file staged: $($File.Name)"
    }
}

$ScanPatterns = @(
    @{ Label = 'private key header'; Regex = '-----BEGIN (?:RSA |EC |OPENSSH |DSA )?PRIVATE KEY-----' },
    @{ Label = 'GitHub token'; Regex = '\bgh[pousr]_[A-Za-z0-9]{20,}\b' },
    @{ Label = 'OpenAI or similar API key'; Regex = '\bsk-[A-Za-z0-9_-]{20,}\b' },
    @{ Label = 'Google API key'; Regex = '\bAIza[0-9A-Za-z_-]{35}\b' },
    @{ Label = 'Bearer token'; Regex = '(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{20,}' },
    @{ Label = 'personal Windows user path'; Regex = '(?i)[A-Z]:\\Users\\[A-Za-z0-9._-]+\\' },
    @{ Label = 'personal skill path'; Regex = '(?i)(?:\\|/)\.(?:gemini|claude|codex)(?:\\|/)[^\s]*skills' },
    @{ Label = 'local env assignment'; Regex = '(?m)^[A-Z0-9_]*(?:API_KEY|SECRET|TOKEN|PASSWORD)=.+' }
)

if ($env:USERNAME -and $env:USERNAME.Length -ge 3) {
    $ScanPatterns += @{
        Label = 'current username leak'
        Regex = "(?i)\b$([regex]::Escape($env:USERNAME))\b"
    }
}

$TextExtensions = @('.md', '.txt')
foreach ($File in $StagedFiles) {
    if (($File.Extension.ToLowerInvariant() -notin $TextExtensions) -and ($File.Name -ne 'LICENSE')) {
        continue
    }
    $Content = [System.IO.File]::ReadAllText($File.FullName)
    foreach ($Rule in $ScanPatterns) {
        if ([regex]::IsMatch($Content, $Rule.Regex)) {
            throw "Release scan failed in $($File.Name): matched $($Rule.Label)."
        }
    }
}

Write-Output "Staged and verified release bundle at: $DistDir"
Get-ChildItem -LiteralPath $DistDir | Select-Object Name, Length
