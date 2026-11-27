$ErrorActionPreference = "Stop"

$Repo = if ($env:BRAKECHECK_REPO) { $env:BRAKECHECK_REPO } else { "btsouth/brakecheck" }
$Version = if ($env:BRAKECHECK_VERSION) { $env:BRAKECHECK_VERSION } else { "latest" }
$InstallDir = if ($env:BRAKECHECK_INSTALL_DIR) { $env:BRAKECHECK_INSTALL_DIR } else { Join-Path $HOME ".local\bin" }

$Target = "x86_64-pc-windows-msvc"
if ($Version -eq "latest") {
    $Url = "https://github.com/$Repo/releases/latest/download/brakecheck-$Target.zip"
} else {
    $Url = "https://github.com/$Repo/releases/download/$Version/brakecheck-$Target.zip"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("brakecheck-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ZipPath = Join-Path $TmpDir "brakecheck.zip"
    Write-Host "Downloading brakecheck ($Target)..."
    Invoke-WebRequest -Uri $Url -OutFile $ZipPath -UseBasicParsing
    Expand-Archive -Path $ZipPath -DestinationPath $TmpDir -Force

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $Dest = Join-Path $InstallDir "brakecheck.exe"
    Move-Item -Force (Join-Path $TmpDir "brakecheck.exe") $Dest

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($UserPath -notlike "*$InstallDir*") {
        $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        Write-Host "Added $InstallDir to your user PATH. Open a new terminal to run 'brakecheck'."
    }
    Write-Host "Installed brakecheck to $Dest"
} finally {
    Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
}
