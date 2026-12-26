<#
.SYNOPSIS
    Builds Sottora end to end: transcription server, app binary, installer, portable zip.

.DESCRIPTION
    Two release variants are produced from the same source:

      cpu   — runs anywhere, ~10x smaller. Recommended for general distribution.
      cuda  — adds the NVIDIA cuBLAS/cuDNN runtime (~1.5 GB) for GPU acceleration.

    The Python server is always frozen inside a dedicated virtualenv so PyInstaller
    only bundles the pinned dependencies for the requested variant.

.PARAMETER Variant
    cpu (default) or cuda.

.PARAMETER SkipServer
    Reuse the existing dist/server instead of rebuilding it. Verified against
    dist/server/.variant so a CUDA bundle is never accidentally packaged as CPU.

.EXAMPLE
    .\build.ps1
    .\build.ps1 -Variant cuda
    .\build.ps1 -Variant cuda -SkipServer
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
$BuildRequirements = 'requirements-build.txt'
$VariantMarker = 'dist\server\.variant'

function Write-Step($text) {
    Write-Host ''
    Write-Host "=== $text ===" -ForegroundColor Cyan
}

function Invoke-Native {
    <#
        Windows PowerShell 5.1 wraps every stderr line from a native executable in an
        ErrorRecord, so with $ErrorActionPreference = 'Stop' the build aborts on the first
        progress line PyInstaller or npm prints. Check $LASTEXITCODE instead.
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
Invoke-Native { py -3.11 --version } 'Python 3.11 check'
Write-Host "  cargo, npm, Python 3.11: OK"

# ---------------------------------------------------------------------------
# 1. Freeze the transcription server
# ---------------------------------------------------------------------------
if ($SkipServer -and (Test-Path 'dist\server\server.exe')) {
    if (Test-Path $VariantMarker) {
        $existingVariant = (Get-Content $VariantMarker -Raw).Trim()
        if ($existingVariant -ne $Variant) {
            throw "dist\server was built for '$existingVariant', not '$Variant'. Re-run without -SkipServer."
        }
    }
    else {
        Write-Warning "dist\server\.variant marker missing; cannot verify variant matches '$Variant'."
    }
    Write-Step "Reusing existing dist\server (-SkipServer, variant=$Variant)"
}
else {
    Write-Step "Preparing virtualenv $VenvDir"
    if (-not (Test-Path $VenvPy)) {
        Invoke-Native { py -3.11 -m venv $VenvDir } 'venv creation'
    }
    Invoke-Native { & $VenvPy -m pip install --quiet -r $Requirements -r $BuildRequirements } "pip install ($Requirements)"
    Write-Host "  dependencies installed from $Requirements + $BuildRequirements"

    Write-Step 'Freezing server with PyInstaller'

    # Only stop instances launched from inside this repository so unrelated server.exe
    # processes elsewhere on the machine are never touched.
    $repoPrefix = [System.IO.Path]::GetFullPath($PSScriptRoot).TrimEnd('\') + '\'
    $running = Get-Process -Name 'Sottora', 'sottora', 'server' -ErrorAction SilentlyContinue |
        Where-Object {
            try {
                $_.Path -and $_.Path.StartsWith($repoPrefix, [System.StringComparison]::OrdinalIgnoreCase)
            }
            catch { $false }
        }
    if ($running) {
        Write-Host "  stopping repo instance ($(($running | Select-Object -Expand ProcessName -Unique) -join ', '))"
        $running | Stop-Process -Force
        Start-Sleep -Seconds 3
    }

    if (Test-Path 'dist\server') { Remove-Item 'dist\server' -Recurse -Force }
    Invoke-Native { & $VenvPy -m PyInstaller --noconfirm --distpath dist --workpath build server.spec } 'PyInstaller'

    # ctranslate2 ships a thin cudnn64_9.dll stub inside _internal\ctranslate2\ even on CPU
    # builds, causing version skew on CUDA builds and false positives on CPU builds.
    $bundledCudnn = 'dist\server\_internal\ctranslate2\cudnn64_9.dll'
    if (Test-Path $bundledCudnn) {
        Remove-Item $bundledCudnn -Force
    }

    if ($Variant -eq 'cuda') {
        Write-Step 'Adding CUDA runtime libraries'
        $sitePackages = (& $VenvPy -c "import sysconfig; print(sysconfig.get_path('purelib'))").Trim()
        $copied = 0
        foreach ($lib in 'cublas', 'cudnn') {
            $src = Join-Path $sitePackages "nvidia\$lib\bin"
            if (Test-Path $src) {
                $dlls = Get-ChildItem "$src\*.dll" | Where-Object { $_.Name -ne 'nvblas64_12.dll' }
                foreach ($dll in $dlls) {
                    Copy-Item $dll.FullName 'dist\server\_internal\' -Force
                    $copied += 1
                }
            }
        }
        if ($copied -eq 0) { throw 'No CUDA DLLs found — is requirements-cuda.txt installed?' }
        Write-Host "  copied $copied CUDA DLLs (matching ctranslate2 cuDNN 9.10)"
    }

    # Prune deeply nested third-party license subtrees inside *.dist-info\licenses to keep
    # portable ZIP extraction safely under Windows MAX_PATH (260 chars).
    Get-ChildItem 'dist\server\_internal' -Directory -Filter '*.dist-info' -ErrorAction SilentlyContinue | ForEach-Object {
        $licDir = Join-Path $_.FullName 'licenses'
        if (Test-Path $licDir) {
            Get-ChildItem $licDir -Directory -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
        }
    }

    # Sanity-check that MSVC C++ runtime was bundled for clean Windows machines
    if (-not (Test-Path 'dist\server\_internal\msvcp140.dll')) {
        Write-Warning 'msvcp140.dll was not bundled in dist\server\_internal — target PCs may need VC++ Redistributable.'
    }

    Set-Content -Path $VariantMarker -Value $Variant -NoNewline

    $serverSize = [math]::Round(((Get-ChildItem 'dist\server' -Recurse -File | Measure-Object Length -Sum).Sum) / 1MB)
    Write-Host "  dist\server ($Variant): $serverSize MB"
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

# Clear only this variant's artifacts so building cpu and cuda sequentially keeps both.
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
