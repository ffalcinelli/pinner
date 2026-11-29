$ErrorActionPreference = 'Stop'

$Repo = "ffalcinelli/pinner"
$GithubUrl = "https://github.com/$Repo"

# Detect Architecture
# `throw` (not `exit`) so a failure never closes the shell running `irm ... | iex`.
$Arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'AMD64') { "amd64" } elseif ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { "arm64" } else {
    throw "Unsupported architecture: $($env:PROCESSOR_ARCHITECTURE)"
}

$AssetName = "pinner-windows-$Arch"
$Extension = "zip"

# Determine install directory
$InstallDir = if (Test-Path "$HOME\.cargo\bin") {
    "$HOME\.cargo\bin"
} elseif (Test-Path "$HOME\.local\bin") {
    "$HOME\.local\bin"
} else {
    $dir = "$HOME\.local\bin"
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $dir
}

Write-Host "Installing pinner to $InstallDir..."

# Resolve the release tag: honor PINNER_VERSION, otherwise follow the
# github.com "latest" redirect (avoids the rate-limited REST API).
if ($env:PINNER_VERSION) {
    $LatestRelease = $env:PINNER_VERSION
} else {
    $Response = Invoke-WebRequest -Uri "$GithubUrl/releases/latest" -Method Head -UseBasicParsing
    # Windows PowerShell exposes ResponseUri, PowerShell 7+ RequestMessage.RequestUri
    $FinalUri = if ($Response.BaseResponse.ResponseUri) { $Response.BaseResponse.ResponseUri } else { $Response.BaseResponse.RequestMessage.RequestUri }
    $LatestRelease = ($FinalUri.AbsoluteUri -split '/releases/tag/')[1]
}

if (-not $LatestRelease) {
    throw "Could not determine latest release version."
}

$BaseUrl = "$GithubUrl/releases/download/$LatestRelease"
$DownloadUrl = "$BaseUrl/$AssetName.$Extension"

# Create a temporary directory
$TempDir = Join-Path $env:TEMP ([Guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $TempDir | Out-Null

try {
    $ZipPath = Join-Path $TempDir "$AssetName.$Extension"
    Write-Host "Downloading $DownloadUrl..."
    Invoke-WebRequest -Uri $DownloadUrl -OutFile $ZipPath -UseBasicParsing

    # Verify the archive against the release's published SHA-256 checksum.
    $SumsPath = Join-Path $TempDir "$AssetName.sha256"
    $HaveSums = $true
    try {
        Invoke-WebRequest -Uri "$BaseUrl/$AssetName.sha256" -OutFile $SumsPath -UseBasicParsing
    } catch {
        $HaveSums = $false
    }
    if ($HaveSums) {
        $Expected = Get-Content $SumsPath |
            ForEach-Object { $parts = $_ -split '\s+', 2; if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq "$AssetName.$Extension") { $parts[0] } } |
            Select-Object -First 1
        if (-not $Expected) { throw "$AssetName.sha256 contains no checksum for $AssetName.$Extension." }
        $Actual = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash
        if ($Actual -ne $Expected.ToUpperInvariant()) {
            throw "Checksum mismatch for $AssetName.$Extension (expected $Expected, got $Actual)."
        }
        Write-Host "Checksum verified."
    } elseif ($env:PINNER_SKIP_CHECKSUM -eq '1') {
        Write-Warning "Release $LatestRelease publishes no checksum; skipping verification (PINNER_SKIP_CHECKSUM=1)."
    } else {
        throw "Could not download the checksum for $AssetName.$Extension from release $LatestRelease. Set PINNER_SKIP_CHECKSUM=1 to install an older release without checksums."
    }

    # Extract
    Expand-Archive -Path $ZipPath -DestinationPath $TempDir -Force

    # Move to install directory
    $ExePath = Join-Path $TempDir "pinner.exe"
    Move-Item -Path $ExePath -Destination (Join-Path $InstallDir "pinner.exe") -Force

    Write-Host "pinner $LatestRelease installed successfully to $InstallDir"

    # Check if InstallDir is in PATH
    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($UserPath -notlike "*$InstallDir*") {
        Write-Host ""
        Write-Host "Warning: $InstallDir is not in your PATH." -ForegroundColor Yellow
        Write-Host "You can add it by running:"
        Write-Host "  [Environment]::SetEnvironmentVariable('Path', `$UserPath + ';$InstallDir', 'User')"
        Write-Host "Then restart your terminal."
    }
} finally {
    Remove-Item -Path $TempDir -Recurse -Force
}
