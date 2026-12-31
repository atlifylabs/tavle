# atlify-board installer for Windows (x86_64).
#
# Usage (PowerShell):
#   irm https://raw.githubusercontent.com/kongeskog/atlify-board/main/install.ps1 | iex
#
# Optional environment variables:
#   $env:ATLIFY_BOARD_VERSION  Specific tag (e.g. v0.1.0). Defaults to latest release.
#   $env:ATLIFY_BOARD_BIN_DIR  Install directory (default: %LOCALAPPDATA%\Programs\atlify-board\bin).

$ErrorActionPreference = "Stop"

$Repo = "kongeskog/atlify-board"

if ($env:ATLIFY_BOARD_VERSION) {
    $Tag = if ($env:ATLIFY_BOARD_VERSION.StartsWith("v")) { $env:ATLIFY_BOARD_VERSION } else { "v$($env:ATLIFY_BOARD_VERSION)" }
} else {
    $Release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "atlify-board-installer" }
    $Tag = $Release.tag_name
}

if (-not $Tag) {
    throw "Failed to resolve atlify-board release tag. Set `$env:ATLIFY_BOARD_VERSION = 'v0.1.0' to override."
}

$Ver = $Tag.TrimStart("v")
$Asset = "atlify-board-$Ver-windows-x86_64.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"

$BinDir = if ($env:ATLIFY_BOARD_BIN_DIR) {
    $env:ATLIFY_BOARD_BIN_DIR
} else {
    Join-Path $env:LOCALAPPDATA "Programs\atlify-board\bin"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("atlify-board-install-" + [System.Guid]::NewGuid().ToString("N"))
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
    $Stage = Join-Path $ExtractDir "atlify-board-$Ver-windows-x86_64"
    Copy-Item (Join-Path $Stage "atlify-board.exe") $BinDir -Force
    Copy-Item (Join-Path $Stage "atlify-board-ui.exe") $BinDir -Force
    Copy-Item (Join-Path $Stage "atlify-board-daemon.exe") $BinDir -Force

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
            $Shortcut = $WshShell.CreateShortcut((Join-Path $StartMenuDir "atlify-board.lnk"))
            $Shortcut.TargetPath = Join-Path $BinDir "atlify-board-ui.exe"
            $Shortcut.IconLocation = "$(Join-Path $BinDir 'atlify-board-ui.exe'),0"
            $Shortcut.Description = "atlify-board decentralized collaborative workspace"
            $Shortcut.Save()
        }
        Start-Process -FilePath "ie4uinit.exe" -ArgumentList "-show" -WindowStyle Hidden -ErrorAction SilentlyContinue
    } catch {
        # Best-effort shortcut / icon cache refresh
    }

    Write-Host ""
    Write-Host "==> atlify-board $Tag installed successfully into $BinDir!"
    Write-Host "  Launch desktop app: atlify-board ui   (or: atlify-board-ui.exe)"
    Write-Host "  CLI help:           atlify-board --help"
} finally {
    if (Test-Path $TmpDir) {
        Remove-Item -Recurse -Force $TmpDir
    }
}
