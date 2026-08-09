<#
.SYNOPSIS
    Builds Sottora end to end: transcription server, app binary, installer, portable zip.

.DESCRIPTION
    Two release variants are produced from the same source:

      cpu   — runs anywhere, ~10x smaller. This is the one to send to people.
      cuda  — adds the NVIDIA cuBLAS/cuDNN runtime (~1.5 GB) for GPU acceleration.

    The Python server is always frozen inside a dedicated virtualenv. Building it against a
    shared global site-packages is what previously produced a 2.2 GB bundle containing torch,
    openai, scipy and yt-dlp — none of which server.py imports.

.PARAMETER Variant
    cpu (default) or cuda.

.PARAMETER SkipServer
    Reuse the existing dist/server instead of rebuilding it. Useful when only Rust or the
    frontend changed, since freezing the server takes several minutes.

.EXAMPLE
    .\build.ps1
    .\build.ps1 -Variant cuda
    .\build.ps1 -SkipServer
#>
[CmdletBinding()]
param(
    [ValidateSet('cpu', 'cuda')]
    [string]$Variant = 'cpu',

    [switch]$SkipServer
)

$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$VenvDir = ".venv-$Variant"
$VenvPy = Join-Path $VenvDir 'Scripts\python.exe'
$Requirements = if ($Variant -eq 'cuda') { 'requirements-cuda.txt' } else { 'requirements.txt' }

function Write-Step($text) {
    Write-Host ''
    Write-Host "=== $text ===" -ForegroundColor Cyan
}

function Invoke-Native {
    <#
        Windows PowerShell 5.1 wraps every stderr line from a native executable in an
        ErrorRecord, so with $ErrorActionPreference = 'Stop' the build aborts on the first
        progress line PyInstaller or npm prints — even on a completely successful run.
        Native tools report failure through their exit code, so that is what we check.
    #>
    param(
        [Parameter(Mandatory)][scriptblock]$Command,
        [Parameter(Mandatory)][string]$What
    )

    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $Command 2>&1 | ForEach-Object { Write-Host $_ }
    }
    finally {
        $ErrorActionPreference = $previous
    }

    if ($LASTEXITCODE -ne 0) {
        throw "$What failed (exit code $LASTEXITCODE)"
    }
}

# ---------------------------------------------------------------------------
# 0. Toolchain check — fail early with a useful message rather than midway
# ---------------------------------------------------------------------------
Write-Step "Checking toolchain ($Variant build)"

$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
foreach ($tool in 'cargo', 'npm', 'py') {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
        throw "$tool not found in PATH. Rust (rustup.rs), Node.js and Python 3.11 are all required."
    }
}
Write-Host "  cargo, npm, py: OK"

# ---------------------------------------------------------------------------
# 1. Freeze the transcription server
# ---------------------------------------------------------------------------
if ($SkipServer -and (Test-Path 'dist\server\server.exe')) {
    Write-Step 'Reusing existing dist\server (-SkipServer)'
}
else {
    Write-Step "Preparing virtualenv $VenvDir"
    if (-not (Test-Path $VenvPy)) {
        Invoke-Native { py -3.11 -m venv $VenvDir } 'venv creation'
    }
    Invoke-Native { & $VenvPy -m pip install --quiet --upgrade pip } 'pip upgrade'
    Invoke-Native { & $VenvPy -m pip install --quiet -r $Requirements } "pip install -r $Requirements"
    Write-Host "  dependencies installed from $Requirements"

    Write-Step 'Freezing server with PyInstaller'

    # A running instance keeps dist\server\_internal\*.pyd open, so wiping the folder fails
    # with "Access to the path is denied" halfway through and leaves a half-deleted bundle.
    $running = Get-Process -Name 'Sottora', 'sottora', 'server' -ErrorAction SilentlyContinue
    if ($running) {
        Write-Host "  stopping running instance ($(($running | Select-Object -Expand ProcessName -Unique) -join ', '))"
        $running | Stop-Process -Force
        Start-Sleep -Seconds 3
    }

    if (Test-Path 'dist\server') { Remove-Item 'dist\server' -Recurse -Force }
    Invoke-Native { & $VenvPy -m PyInstaller --noconfirm --distpath dist --workpath build server.spec } 'PyInstaller'

    if ($Variant -eq 'cuda') {
        Write-Step 'Adding CUDA runtime libraries'
        $sitePackages = & $VenvPy -c "import site; print(site.getsitepackages()[1])"
        $copied = 0
        foreach ($lib in 'cublas', 'cudnn') {
            $src = Join-Path $sitePackages "nvidia\$lib\bin"
            if (Test-Path $src) {
                Copy-Item "$src\*.dll" 'dist\server\_internal\' -Force
                $copied += (Get-ChildItem "$src\*.dll").Count
            }
        }
        if ($copied -eq 0) { throw 'No CUDA DLLs found — is requirements-cuda.txt installed?' }
        Write-Host "  copied $copied CUDA DLLs"
    }

    $serverSize = [math]::Round(((Get-ChildItem 'dist\server' -Recurse -File | Measure-Object Length -Sum).Sum) / 1MB)
    Write-Host "  dist\server: $serverSize MB"
}

# ---------------------------------------------------------------------------
# 2. Build the app and its installer
# ---------------------------------------------------------------------------
Write-Step 'Building app + NSIS installer'
if (-not (Test-Path 'node_modules')) {
    Invoke-Native { npm install } 'npm install'
}
Invoke-Native { npm run tauri build } 'tauri build'

# ---------------------------------------------------------------------------
# 3. Assemble a portable folder and zip it
# ---------------------------------------------------------------------------
Write-Step 'Assembling portable build'

$version = (Get-Content 'src-tauri\tauri.conf.json' -Raw | ConvertFrom-Json).version
$stem = "Sottora-$version-$Variant"
$portableDir = "release\$stem-portable"

# Clear only this variant's artifacts. Wiping the whole release folder would throw away the
# other variant's installer whenever both are built one after the other.
Get-Item "release\$stem*" -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force
New-Item -ItemType Directory -Path $portableDir -Force | Out-Null

Copy-Item 'src-tauri\target\release\sottora.exe' (Join-Path $portableDir 'Sottora.exe')
Copy-Item 'dist\server' (Join-Path $portableDir 'server') -Recurse
Copy-Item 'README.md' $portableDir -ErrorAction SilentlyContinue
Copy-Item 'LICENSE' $portableDir -ErrorAction SilentlyContinue

Compress-Archive -Path "$portableDir\*" -DestinationPath "release\$stem-portable.zip" -CompressionLevel Optimal
Remove-Item $portableDir -Recurse -Force

# Collect the installer next to the zip so everything shippable lives in release\
$installer = Get-ChildItem 'src-tauri\target\release\bundle\nsis\*.exe' -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime | Select-Object -Last 1
if ($installer) {
    Copy-Item $installer.FullName "release\$stem-setup.exe"
}

# ---------------------------------------------------------------------------
Write-Step 'Done'
Get-ChildItem 'release' -File |
    Select-Object Name, @{ N = 'MB'; E = { [math]::Round($_.Length / 1MB, 1) } } |
    Format-Table -AutoSize
Write-Host "Artifacts are in .\release" -ForegroundColor Green
