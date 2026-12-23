& {
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"

    # PowerShell 5.1 defaults to older TLS versions; GitHub requires TLS 1.2+.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $Repo = "mattpjohnston/pace"
    $Target = "x86_64-pc-windows-msvc"
    $RawInstallDir = if ($env:PACE_INSTALL_DIR) { $env:PACE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\pace" }
    $InstallDir = [System.IO.Path]::GetFullPath($RawInstallDir)
    $RootDir = [System.IO.Path]::GetPathRoot($InstallDir)
    if ($InstallDir -ne $RootDir) {
        $InstallDir = $InstallDir.TrimEnd('\', '/')
    }

    function Resolve-LatestTag {
        $headers = @{ "Accept" = "application/vnd.github+json"; "User-Agent" = "pace-installer" }
        try {
            $latest = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers
            if ($latest -and $latest.tag_name) {
                return [string]$latest.tag_name
            }
        } catch {
            $resp = if ($_.Exception.PSObject.Properties["Response"]) { $_.Exception.Response } else { $null }
            if (-not $resp -or [int]$resp.StatusCode -ne 404) {
                throw
            }
        }
        $releases = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases?per_page=20" -Headers $headers
        $published = @($releases | Where-Object { -not $_.draft })
        $stable = @($published | Where-Object { -not $_.prerelease })
        $chosen = if ($stable.Count -gt 0) { $stable[0] } elseif ($published.Count -gt 0) { $published[0] } else { $null }
        if (-not $chosen -or -not $chosen.tag_name) {
            throw "Failed to resolve latest release tag from GitHub."
        }
        return [string]$chosen.tag_name
    }

    function Add-UserPathEntry([string]$Entry) {
        $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
        if (-not $envKey) {
            throw "Unable to open HKCU\Environment for writing."
        }
        try {
            $raw = $envKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            if ($envKey.GetValueNames() -contains "Path") {
                $kind = $envKey.GetValueKind("Path")
            }
            $parts = @()
            if ($raw) {
                $parts = @([string]$raw -split ";" | Where-Object { $_ })
            }
            $normalizedParts = $parts | ForEach-Object { $_.TrimEnd('\', '/') }
            if ($normalizedParts -inotcontains $Entry) {
                $newValue = (@($parts) + $Entry) -join ";"
                $envKey.SetValue("Path", $newValue, $kind)
                Write-Host "Added $Entry to your User PATH. Open a new terminal to pick it up."
            }
        } finally {
            $envKey.Close()
        }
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
            if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
                $name = ($Matches[2].Trim() -replace '^\./', '')
                if ($name -eq $Archive) {
                    $Expected = $Matches[1].ToLowerInvariant()
                    break
                }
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
        if (-not (Test-Path $ExeSrc -PathType Leaf)) {
            throw "Extracted archive did not contain pace.exe."
        }

        New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
        Copy-Item -Path $ExeSrc -Destination (Join-Path $InstallDir "pace.exe") -Force

        Add-UserPathEntry $InstallDir

        $VersionOutput = & (Join-Path $InstallDir "pace.exe") --version
        Write-Host "Installed $VersionOutput to $InstallDir\pace.exe"
        Write-Host "Run 'pace setup' to inspect detected providers."
    } finally {
        if (Test-Path $TempDir) {
            Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}
