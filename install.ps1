# Tavle installer for Windows (x86_64).
#
# Usage (PowerShell):
#   irm https://raw.githubusercontent.com/atlifylabs/tavle/main/install.ps1 | iex
#
# Optional environment variables:
#   $env:TAVLE_VERSION  Specific tag (e.g. v0.1.0). Defaults to latest release.
#   $env:TAVLE_BIN_DIR  Install directory (default: %LOCALAPPDATA%\Programs\Tavle\bin).

$ErrorActionPreference = "Stop"

$Repo = "atlifylabs/tavle"

$RequestedVersion = if ($env:TAVLE_VERSION) { $env:TAVLE_VERSION } else { $env:ATLIFY_BOARD_VERSION }
if ($RequestedVersion) {
    $Tag = if ($RequestedVersion.StartsWith("v")) { $RequestedVersion } else { "v$RequestedVersion" }
} else {
    $Release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "Tavle-installer" }
    $Tag = $Release.tag_name
}

if (-not $Tag) {
    throw "Failed to resolve Tavle release tag. Set `$env:TAVLE_VERSION = 'v0.1.0' to override."
}

$Ver = $Tag.TrimStart("v")
$Asset = "tavle-$Ver-windows-x86_64.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"

$PreviousBinDir = Join-Path $env:LOCALAPPDATA "Programs\atlify-board\bin"
$BinDir = if ($env:TAVLE_BIN_DIR) {
    $env:TAVLE_BIN_DIR
} elseif ($env:ATLIFY_BOARD_BIN_DIR) {
    $env:ATLIFY_BOARD_BIN_DIR
} elseif (Test-Path -LiteralPath (Join-Path $PreviousBinDir "atlify-board.exe")) {
    $PreviousBinDir
} else {
    Join-Path $env:LOCALAPPDATA "Programs\Tavle\bin"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("Tavle-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ZipPath = Join-Path $TmpDir $Asset
    Write-Host "==> Downloading $Asset ($Tag)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Asset" -OutFile $ZipPath

    $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"
    try {
        Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath
        $ExpectedLine = Get-Content $SumsPath | Where-Object { $_ -match "\s+\*?$([regex]::Escape($Asset))$" } | Select-Object -First 1
        if ($ExpectedLine) {
            $ExpectedHash = ($ExpectedLine -split "\s+")[0].ToLowerInvariant()
            $ActualHash = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($ExpectedHash -ne $ActualHash) {
                throw "SHA-256 mismatch for $Asset (expected $ExpectedHash, got $ActualHash)"
            }
            Write-Host "==> Verified SHA-256 checksum for $Asset"
        }
    } catch {
        if ($_.Exception.Message -like "SHA-256 mismatch*") { throw }
    }

    $ExtractDir = Join-Path $TmpDir "extracted"
    Expand-Archive -Path $ZipPath -DestinationPath $ExtractDir -Force

    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    $Stage = Join-Path $ExtractDir "tavle-$Ver-windows-x86_64"
    $Cli = Join-Path $Stage "tavle.exe"
    $PreviousCli = Join-Path $Stage "atlify-board.exe"
    if (!(Test-Path -LiteralPath $Cli)) { $Cli = $PreviousCli }
    Copy-Item -LiteralPath $Cli -Destination (Join-Path $BinDir "tavle.exe") -Force
    if (Test-Path -LiteralPath $PreviousCli) {
        Copy-Item -LiteralPath $PreviousCli -Destination $BinDir -Force
    }
    Copy-Item (Join-Path $Stage "tavle-ui.exe") $BinDir -Force
    Copy-Item (Join-Path $Stage "tavle-daemon.exe") $BinDir -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathParts = @()
    if ($UserPath) { $PathParts = $UserPath -split ";" }
    if ($PathParts -notcontains $BinDir) {
        $NewPath = if ($UserPath) { "$UserPath;$BinDir" } else { $BinDir }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        $env:Path = "$env:Path;$BinDir"
        Write-Host "==> Added $BinDir to your user PATH"
    }

    # Create or refresh Start Menu shortcut with explicit icon binding and flush Explorer's icon cache
    try {
        $StartMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
        if (Test-Path $StartMenuDir) {
            $WshShell = New-Object -ComObject WScript.Shell
            $Shortcut = $WshShell.CreateShortcut((Join-Path $StartMenuDir "Tavle.lnk"))
            $Shortcut.TargetPath = Join-Path $BinDir "tavle-ui.exe"
            $Shortcut.IconLocation = "$(Join-Path $BinDir 'tavle-ui.exe'),0"
            $Shortcut.Description = "Tavle decentralized collaborative workspace"
            $Shortcut.Save()
            $PreviousLink = Join-Path $StartMenuDir "atlify-board.lnk"
            if ((Test-Path -LiteralPath $PreviousLink) -and
                ($WshShell.CreateShortcut($PreviousLink).TargetPath -eq $Shortcut.TargetPath)) {
                Remove-Item -LiteralPath $PreviousLink
            }
        }
        Start-Process -FilePath "ie4uinit.exe" -ArgumentList "-show" -WindowStyle Hidden -ErrorAction SilentlyContinue
    } catch {
        # Best-effort shortcut / icon cache refresh
    }

    Write-Host ""
    Write-Host "==> Tavle $Tag installed successfully into $BinDir!"
    Write-Host "  Launch desktop app: tavle ui   (or: tavle-ui.exe)"
    Write-Host "  CLI help:           tavle --help"
} finally {
    if (Test-Path $TmpDir) {
        Remove-Item -Recurse -Force $TmpDir
    }
}
