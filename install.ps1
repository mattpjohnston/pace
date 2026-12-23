Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# PowerShell 5.1 defaults to older TLS versions; GitHub requires TLS 1.2+.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repo = "mattpjohnston/pace"
$Target = "x86_64-pc-windows-msvc"
$InstallDir = if ($env:PACE_INSTALL_DIR) { $env:PACE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\pace" }

function Resolve-LatestTag {
    $effective = (Invoke-WebRequest -Uri "https://github.com/$Repo/releases/latest" -MaximumRedirection 10 -UseBasicParsing -Method Head).BaseResponse.ResponseUri.AbsoluteUri
    if (-not $effective) {
        throw "Failed to resolve latest release tag from GitHub."
    }
    $tag = $effective.TrimEnd("/").Split("/")[-1]
    if (-not $tag -or $tag -eq "latest") {
        throw "Failed to resolve latest release tag from GitHub."
    }
    return $tag
}

if ($env:PACE_VERSION) {
    $Tag = $env:PACE_VERSION.Trim()
    if ($Tag -notmatch '^[vV]') { $Tag = "v$Tag" }
    if ($Tag.StartsWith("V")) { $Tag = "v" + $Tag.Substring(1) }
} else {
    $Tag = Resolve-LatestTag
}

if ($Tag -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') {
    throw "Invalid release tag '$Tag' (expected vX.Y.Z)."
}

$Archive = "pace-$Tag-$Target.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("pace-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TempDir -Force | Out-Null

try {
    $ArchivePath = Join-Path $TempDir $Archive
    $SumsPath = Join-Path $TempDir "SHA256SUMS.txt"
    Write-Host "Downloading $Archive ($Tag)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -UseBasicParsing

    $Expected = $null
    foreach ($line in Get-Content $SumsPath) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$' -and $Matches[2].Trim() -eq $Archive) {
            $Expected = $Matches[1].ToLowerInvariant()
            break
        }
    }
    if (-not $Expected) {
        throw "$Archive missing from SHA256SUMS.txt."
    }

    $Actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Actual -ne $Expected) {
        throw "SHA-256 mismatch for $Archive.`n  expected: $Expected`n  actual:   $Actual"
    }

    $ExtractDir = Join-Path $TempDir "extract"
    Expand-Archive -Path $ArchivePath -DestinationPath $ExtractDir -Force
    $ExeSrc = Join-Path $ExtractDir "pace.exe"
    if (-not (Test-Path $ExeSrc)) {
        throw "Extracted archive did not contain pace.exe."
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    Copy-Item -Path $ExeSrc -Destination (Join-Path $InstallDir "pace.exe") -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathParts = if ($UserPath) { $UserPath -split ";" | Where-Object { $_ } } else { @() }
    if ($PathParts -notcontains $InstallDir) {
        $NewPath = (@($PathParts) + $InstallDir) -join ";"
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        Write-Host "Added $InstallDir to your User PATH. Open a new terminal to pick it up."
    }

    $VersionOutput = & (Join-Path $InstallDir "pace.exe") --version
    Write-Host "Installed $VersionOutput to $InstallDir\pace.exe"
    Write-Host "Run 'pace setup' to inspect detected providers."
} finally {
    if (Test-Path $TempDir) {
        Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
