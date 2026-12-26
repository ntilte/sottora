; NSIS hooks for Sottora: stop any orphaned server.exe running inside $INSTDIR
; before upgrading or uninstalling so DLL/file locks do not abort installation.

!macro _SottoraStopLocalServer
  IfFileExists "$INSTDIR\*.*" 0 +3
    nsExec::Exec 'powershell.exe -NoProfile -NonInteractive -WindowStyle Hidden -Command "$$dir = [System.IO.Path]::GetFullPath(\"$INSTDIR\").TrimEnd(\"\\\") + \"\\\"; Get-Process -Name server -ErrorAction SilentlyContinue | Where-Object { $$_.Path -and $$_.Path.StartsWith($$dir, [System.StringComparison]::OrdinalIgnoreCase) } | Stop-Process -Force"'
    Sleep 500
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro _SottoraStopLocalServer
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro _SottoraStopLocalServer
!macroend
