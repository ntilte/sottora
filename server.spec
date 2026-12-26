# -*- mode: python ; coding: utf-8 -*-
"""PyInstaller spec for the Sottora transcription server.

Build through build.ps1, which creates a clean virtualenv first. The excludes below are a
safety net for anyone who builds from a shared environment: without them PyInstaller happily
sweeps in whatever else is installed, which is how a 250 MB bundle became 2.2 GB.
"""
from PyInstaller.utils.hooks import collect_all

datas = []
binaries = []
hiddenimports = ['ctranslate2', 'faster_whisper', 'socksio', 'truststore']

for pkg in ('faster_whisper', 'ctranslate2'):
    pkg_datas, pkg_binaries, pkg_hidden = collect_all(pkg)
    datas += pkg_datas
    binaries += pkg_binaries
    hiddenimports += pkg_hidden

# Heavyweights that are never imported by server.py. Each one costs tens to hundreds of MB.
EXCLUDES = [
    'torch', 'torchvision', 'torchaudio',
    'matplotlib', 'tensorboard',
    'scipy', 'sklearn', 'pandas',
    'openai', 'mcp', 'anthropic',
    'PIL', 'pillow',
    'yt_dlp', 'mutagen', 'websockets', 'curl_cffi',
    'bs4', 'beautifulsoup4', 'lxml',
    'uvicorn', 'starlette', 'fastapi', 'pydantic',
    'cryptography', 'Cryptodome', 'secretstorage',
    'IPython', 'jupyter', 'notebook',
    'tkinter', 'test', 'unittest',
    'typer', 'rich', 'pygments', 'markdown_it',
    'pydoc', 'doctest', 'pdb', 'sqlite3',
]

a = Analysis(
    ['server.py'],
    pathex=[],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    hookspath=[],
    hooksconfig={},
    runtime_hooks=[],
    excludes=EXCLUDES,
    noarchive=False,
    optimize=0,
)
pyz = PYZ(a.pure)

exe = EXE(
    pyz,
    a.scripts,
    [],
    exclude_binaries=True,
    name='server',
    debug=False,
    bootloader_ignore_signals=False,
    strip=False,
    upx=False,
    # Keep the console subsystem: server.py logs with print(), and PyInstaller's windowed mode
    # gives it a null stdout. No window actually appears — Rust spawns this with CREATE_NO_WINDOW,
    # and running server.exe by hand for debugging then still shows its output.
    console=True,
    disable_windowed_traceback=False,
    argv_emulation=False,
    target_arch=None,
    codesign_identity=None,
    entitlements_file=None,
)
coll = COLLECT(
    exe,
    a.binaries,
    a.datas,
    strip=False,
    upx=False,
    upx_exclude=[],
    name='server',
)
