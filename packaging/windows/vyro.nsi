; Vyro: Windows per-user installer (NSIS 3, builds on Linux without root).
;
; Built by scripts/windows-package.py with:
;   /DPACKAGE_DIR=<staged Vyro folder> /DOUT_FILE=<setup.exe>
;   /DAPP_VERSION=<version>
;
; Properties: per-user install under %LOCALAPPDATA%\Programs\VYRO, no admin, replaces
; the earlier build of this app, optional ytmd:// registration (unchecked by
; default), clean uninstall of app files/shortcuts/registry.

Unicode true
!ifndef APP_VERSION
  !define APP_VERSION "0.0.0"
!endif
!ifndef PACKAGE_DIR
  !error "PACKAGE_DIR must be defined"
!endif
!ifndef OUT_FILE
  !error "OUT_FILE must be defined"
!endif

!define APP_NAME "Vyro"
!define APP_ID "vyro"
!define APP_PUBLISHER "Vyro contributors"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\vyro"

Name "${APP_NAME}"
Caption "${APP_NAME} ${APP_VERSION} Setup"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\VYRO"
InstallDirRegKey HKCU "Software\vyro" "InstallDir"
RequestExecutionLevel user
ShowInstDetails show
ShowUninstDetails show

Var OldInstallDir
Var HelperExe
Var TargetExe
Var LegacyDir
Var MagpiDir

; The build before the rename. Its data folder is never touched: the app copies it on
; first start and keeps it.
!define OLD_ID "ytmdesktop-rs"
!define OLD_NAME "ytmdesktop-rs"
; The previous app (Magpi 0.7.x), replaced by Vyro in place.
!define MAGPI_ID "magpi"
!define MAGPI_NAME "Magpi"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define APPROVED_KEY "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"

VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=1033 "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey /LANG=1033 "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=1033 "FileVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "${APP_PUBLISHER}"

!include "LogicLib.nsh"
!include "MUI2.nsh"
!include "StrFunc.nsh"
${StrStr}
!define MUI_ABORTWARNING
!define MUI_ICON "${PACKAGE_DIR}/vyro.ico"
!define MUI_UNICON "${PACKAGE_DIR}/vyro.ico"
!define MUI_DIRECTORYPAGE_VERIFYONLEAVE
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirectoryLeave
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Delete only files this installer ships (or shipped in an earlier version). Never a
; recursive delete of the chosen install folder: the user may have chosen a folder that
; also contains their own files.
!macro DeleteInstalledFiles BASE
  Delete "${BASE}\vyro.exe"
  Delete "${BASE}\vyro.exe.new"
  Delete "${BASE}\vyro.exe.old"
  Delete "${BASE}\WebView2Loader.dll"
  Delete "${BASE}\vyro.ico"
  Delete "${BASE}\LICENSE"
  Delete "${BASE}\WEBVIEW2-LICENSE.txt"
  Delete "${BASE}\WEBVIEW2-NOTICE.txt"
  Delete "${BASE}\THIRD-PARTY-NOTICES.txt"
  Delete "${BASE}\README.md"
  Delete "${BASE}\WINDOWS-README.txt"
  Delete "${BASE}\README-FIRST-TRY.txt"
  Delete "${BASE}\Start Vyro (classic graphics).cmd"
  Delete "${BASE}\BUILD-INFO.txt"
  Delete "${BASE}\MicrosoftEdgeWebView2Setup.exe"
  Delete "${BASE}\vyro.cmd"
  Delete "${BASE}\magpi.exe"
  Delete "${BASE}\magpi.exe.new"
  Delete "${BASE}\magpi.exe.old"
  Delete "${BASE}\magpi.ico"
  Delete "${BASE}\magpi.cmd"
  Delete "${BASE}\Start Magpi (classic graphics).cmd"
  Delete "${BASE}\assets\magpi.png"
  Delete "${BASE}\assets\magpi_white.png"
  Delete "${BASE}\assets\magpi_black.png"
  Delete "${BASE}\assets\vyro.png"
  Delete "${BASE}\assets\vyro_white.png"
  Delete "${BASE}\assets\vyro_black.png"
  Delete "${BASE}\assets\tray.ico"
  Delete "${BASE}\assets\tray-light.ico"
  Delete "${BASE}\assets\trayTemplate.png"
  Delete "${BASE}\assets\trayTemplate@2x.png"
  Delete "${BASE}\assets\controls\pause-button.png"
  Delete "${BASE}\assets\controls\play-button.png"
  Delete "${BASE}\assets\controls\play-next-button.png"
  Delete "${BASE}\assets\controls\play-previous-button.png"
  Delete "${BASE}\uninstall.exe"
!macroend

!macro RemoveInstalledDirs BASE
  RMDir "${BASE}\assets\controls"
  RMDir "${BASE}\assets"
  RMDir "${BASE}"
!macroend

Function CheckRunningApp
  IfFileExists "$HelperExe" 0 helper_absent
  nsExec::ExecToStack /TIMEOUT=15000 '"$HelperExe" --ytm-installer-check-running "$TargetExe"'
  Pop $0
  Pop $1
  ${If} $0 == "2"
    IfSilent close_silent
    MessageBox MB_YESNO|MB_ICONQUESTION "Vyro is running from $TargetExe. Close it now so files can be replaced safely? Your settings and sign-in are kept. The Electron app is never touched." IDNO abort_running
    Goto do_close
  close_silent:
    DetailPrint "Vyro is running; closing it for silent Setup..."
  do_close:
    nsExec::ExecToStack /TIMEOUT=15000 '"$HelperExe" --ytm-installer-close-running "$TargetExe"'
    Pop $0
    Pop $1
    ${If} $0 != "0"
      Goto abort_running
    ${EndIf}
  ${ElseIf} $0 != "0"
    Goto abort_running
  ${EndIf}
  Return
helper_absent:
  IfFileExists "$TargetExe" 0 helper_absent_ok
  Goto abort_running
helper_absent_ok:
  Return
abort_running:
  DetailPrint "Vyro could not be checked or closed safely; no files were replaced."
  IfSilent abort_running_silent
  MessageBox MB_ICONSTOP "Vyro is still running or could not be closed safely. Quit it from the tray (Quit) and run Setup again. No files were replaced." /SD IDOK
abort_running_silent:
  SetErrorLevel 2
  Abort
FunctionEnd

Function un.CheckRunningApp
  IfFileExists "$HelperExe" 0 un.helper_absent
  nsExec::ExecToStack /TIMEOUT=15000 '"$HelperExe" --ytm-installer-check-running "$TargetExe"'
  Pop $0
  Pop $1
  ${If} $0 == "2"
    IfSilent un.close_silent
    MessageBox MB_YESNO|MB_ICONQUESTION "Vyro is running from $TargetExe. Close it now so it can be uninstalled safely? Your settings and sign-in are kept. The Electron app is never touched." IDNO un.abort_running
    Goto un.do_close
  un.close_silent:
    DetailPrint "Vyro is running; closing it for silent uninstall..."
  un.do_close:
    nsExec::ExecToStack /TIMEOUT=15000 '"$HelperExe" --ytm-installer-close-running "$TargetExe"'
    Pop $0
    Pop $1
    ${If} $0 != "0"
      Goto un.abort_running
    ${EndIf}
  ${ElseIf} $0 != "0"
    Goto un.abort_running
  ${EndIf}
  Return
un.helper_absent:
  IfFileExists "$TargetExe" 0 un.helper_absent_ok
  Goto un.abort_running
un.helper_absent_ok:
  Return
un.abort_running:
  DetailPrint "Vyro could not be checked or closed safely; no files were removed."
  IfSilent un.abort_running_silent
  MessageBox MB_ICONSTOP "Vyro is still running or could not be closed safely. Quit it from the tray (Quit) and run the uninstaller again. No files were removed." /SD IDOK
un.abort_running_silent:
  SetErrorLevel 2
  Abort
FunctionEnd

; Refuse drive roots/system folders and an existing folder that contains unrelated files.
; Called from the directory page and again in the install section (silent mode skips pages).
Function CheckInstallDir
  StrLen $0 $INSTDIR
  StrCpy $1 $INSTDIR 1 -1
  ${If} $0 < 4
  ${AndIf} $1 == "\"
    Goto reject_install_dir
  ${EndIf}
  StrCmp $INSTDIR "$WINDIR" reject_install_dir
  StrCmp $INSTDIR "$SYSDIR" reject_install_dir
  StrCmp $INSTDIR "$PROGRAMFILES" reject_install_dir
  StrCmp $INSTDIR "$PROGRAMFILES32" reject_install_dir
  StrCmp $INSTDIR "$PROGRAMFILES64" reject_install_dir
  StrCmp $INSTDIR "$COMMONFILES" reject_install_dir
  StrCmp $INSTDIR "$COMMONFILES32" reject_install_dir
  StrCmp $INSTDIR "$COMMONFILES64" reject_install_dir
  StrCmp $INSTDIR "$APPDATA" reject_install_dir
  StrCmp $INSTDIR "$LOCALAPPDATA" reject_install_dir
  StrCmp $INSTDIR "$DESKTOP" reject_install_dir
  StrCmp $INSTDIR "$DOCUMENTS" reject_install_dir
  StrCmp $INSTDIR "$PROFILE" reject_install_dir
  IfFileExists "$INSTDIR\*.*" install_dir_exists
  IfFileExists "$INSTDIR" 0 install_dir_ok
  Goto reject_install_dir
install_dir_exists:
  ; Allow an existing non-empty folder only when it is our recorded install folder
  ; (upgrade); a folder merely containing a same-named executable is not ours.
  ${If} $OldInstallDir != ""
  ${AndIf} $INSTDIR == $OldInstallDir
    Goto install_dir_ok
  ${EndIf}
  ClearErrors
  FindFirst $0 $1 "$INSTDIR\*.*"
  IfErrors install_dir_ok
install_dir_loop:
  StrCmp $1 "" install_dir_empty
  StrCmp $1 "." install_dir_next
  StrCmp $1 ".." install_dir_next
  FindClose $0
  Goto reject_nonempty_dir
install_dir_next:
  ClearErrors
  FindNext $0 $1
  IfErrors install_dir_empty
  Goto install_dir_loop
install_dir_empty:
  FindClose $0
  Goto install_dir_ok
reject_nonempty_dir:
  DetailPrint "Refusing existing non-empty install folder: $INSTDIR"
  MessageBox MB_OK|MB_ICONSTOP "Choose a new folder, an empty folder, or an existing Vyro install folder. Installing into a folder that already contains other files could overwrite them." /SD IDOK
  SetErrorLevel 4
  Abort
reject_install_dir:
  DetailPrint "Refusing unsafe install folder: $INSTDIR"
  MessageBox MB_OK|MB_ICONSTOP "Choose a folder dedicated to Vyro, not a drive root or a Windows/user system folder." /SD IDOK
  SetErrorLevel 4
  Abort
install_dir_ok:
FunctionEnd

Function DirectoryLeave
  GetInstDirError $0
  ${If} $0 == 1
    MessageBox MB_OK|MB_ICONSTOP "The installation folder is not valid. Choose another folder." /SD IDOK
    SetErrorLevel 4
    Abort
  ${ElseIf} $0 == 2
    MessageBox MB_OK|MB_ICONSTOP "There is not enough free disk space in the installation folder." /SD IDOK
    SetErrorLevel 4
    Abort
  ${EndIf}
  ReadRegStr $OldInstallDir HKCU "Software\vyro" "InstallDir"
  Call CheckInstallDir
  ; A rejected attempt used Abort to stay on the directory page; clear that error
  ; level once a valid folder is accepted so a corrected install still exits 0.
  SetErrorLevel 0
FunctionEnd

; Takes over from the earlier build once Vyro is fully in place: sign-in start,
; ytmd:// command, shortcuts, program files and its Apps list entry.
Function ReplaceEarlierBuild
  ; Previous app (Magpi 0.7.x): same install folder, rename executable/shortcuts and
  ; keep the user's data folder (Vyro copies it on first start).
  ReadRegStr $MagpiDir HKCU "Software\${MAGPI_ID}" "InstallDir"
  ${If} $MagpiDir != ""
    ; Autostart value magpi -> vyro if it pointed at the Magpi exe.
    ReadRegStr $0 HKCU "${RUN_KEY}" "${MAGPI_ID}"
    StrCmp $0 '"$MagpiDir\${MAGPI_ID}.exe"' magpi_autostart
    StrCmp $0 '"\\?\$MagpiDir\${MAGPI_ID}.exe"' magpi_autostart
    Goto magpi_autostart_done
  magpi_autostart:
    WriteRegStr HKCU "${RUN_KEY}" "vyro" '"$INSTDIR\vyro.exe"'
    DeleteRegValue HKCU "${RUN_KEY}" "${MAGPI_ID}"
  magpi_autostart_done:
    ; ytmd:// command magpi -> vyro if it pointed at the Magpi exe.
    ReadRegStr $0 HKCU "Software\Classes\ytmd\shell\open\command" ""
    StrCmp $0 '"$MagpiDir\${MAGPI_ID}.exe" "%1"' magpi_protocol
    StrCmp $0 '"\\?\$MagpiDir\${MAGPI_ID}.exe" "%1"' magpi_protocol
    Goto magpi_protocol_done
  magpi_protocol:
    WriteRegStr HKCU "Software\Classes\ytmd\shell\open\command" "" '"$INSTDIR\vyro.exe" "%1"'
    ReadRegStr $1 HKCU "Software\${MAGPI_ID}" "PreviousProtocolCommand"
    StrCmp $1 "" 0 magpi_prev
    Goto magpi_protocol_done
  magpi_prev:
    WriteRegStr HKCU "Software\vyro" "PreviousProtocolCommand" "$1"
    WriteRegStr HKCU "Software\vyro" "ProtocolRegistered" "1"
  magpi_protocol_done:
    ; Start Menu / desktop shortcuts named after the old app.
    IfFileExists "$DESKTOP\${MAGPI_NAME}.lnk" 0 no_magpi_desktop
      CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\vyro.exe" "" "$INSTDIR\vyro.ico" 0
      Delete "$DESKTOP\${MAGPI_NAME}.lnk"
  no_magpi_desktop:
    Delete "$SMPROGRAMS\${MAGPI_NAME}\${MAGPI_NAME}.lnk"
    Delete "$SMPROGRAMS\${MAGPI_NAME}\Uninstall ${MAGPI_NAME}.lnk"
    RMDir "$SMPROGRAMS\${MAGPI_NAME}"
    DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${MAGPI_ID}"
    DeleteRegKey HKCU "Software\${MAGPI_ID}"
    ; Remove old Magpi files from its install folder only (explicit list).
    ${If} $MagpiDir != ""
      Delete "$MagpiDir\${MAGPI_ID}.exe"
      Delete "$MagpiDir\${MAGPI_ID}.exe.new"
      Delete "$MagpiDir\${MAGPI_ID}.exe.old"
      Delete "$MagpiDir\${MAGPI_ID}.ico"
      Delete "$MagpiDir\${MAGPI_ID}.cmd"
      Delete "$MagpiDir\Start Magpi (classic graphics).cmd"
      Delete "$MagpiDir\assets\magpi.png"
      Delete "$MagpiDir\assets\magpi_white.png"
      Delete "$MagpiDir\assets\magpi_black.png"
      Delete "$MagpiDir\assets\vyro.png"
    ${EndIf}
  ${EndIf}

  ${If} $LegacyDir == ""
    Return
  ${EndIf}

  ReadRegStr $0 HKCU "${RUN_KEY}" "${OLD_ID}"
  StrCmp $0 '"$LegacyDir\${OLD_ID}.bin.exe"' move_autostart
  StrCmp $0 '"\\?\$LegacyDir\${OLD_ID}.bin.exe"' move_autostart
  StrCmp $0 '"$LegacyDir\${OLD_ID}.cmd"' move_autostart
  Goto autostart_moved
move_autostart:
  WriteRegStr HKCU "${RUN_KEY}" "vyro" '"$INSTDIR\vyro.exe"'
  DeleteRegValue HKCU "${RUN_KEY}" "${OLD_ID}"
  ; Keep a "disabled" choice made in Task Manager.
  nsExec::ExecToStack 'reg query "HKCU\${APPROVED_KEY}" /v ${OLD_ID}'
  Pop $1
  Pop $2
  ${StrStr} $3 $2 "REG_BINARY    03"
  ${If} $3 != ""
    nsExec::ExecToStack 'reg add "HKCU\${APPROVED_KEY}" /v vyro /t REG_BINARY /d 030000000000000000000000 /f'
    Pop $1
    Pop $2
  ${EndIf}
  DeleteRegValue HKCU "${APPROVED_KEY}" "${OLD_ID}"
autostart_moved:

  ReadRegStr $0 HKCU "Software\Classes\ytmd\shell\open\command" ""
  StrCmp $0 '"$LegacyDir\${OLD_ID}.cmd" "%1"' move_protocol
  StrCmp $0 '"$LegacyDir\${OLD_ID}.bin.exe" "%1"' move_protocol
  StrCmp $0 '"\\?\$LegacyDir\${OLD_ID}.bin.exe" "%1"' move_protocol
  Goto protocol_moved
move_protocol:
  WriteRegStr HKCU "Software\Classes\ytmd\shell\open\command" "" '"$INSTDIR\vyro.exe" "%1"'
  ReadRegStr $1 HKCU "Software\${OLD_ID}" "PreviousProtocolCommand"
  WriteRegStr HKCU "Software\vyro" "PreviousProtocolCommand" "$1"
  WriteRegStr HKCU "Software\vyro" "ProtocolRegistered" "1"
protocol_moved:

  IfFileExists "$DESKTOP\${OLD_NAME}.lnk" 0 no_old_desktop
    CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\vyro.exe" "" "$INSTDIR\vyro.ico" 0
    Delete "$DESKTOP\${OLD_NAME}.lnk"
no_old_desktop:
  Delete "$SMPROGRAMS\${OLD_NAME}\${OLD_NAME}.lnk"
  Delete "$SMPROGRAMS\${OLD_NAME}\Uninstall ${OLD_NAME}.lnk"
  RMDir "$SMPROGRAMS\${OLD_NAME}"

  ; Explicit names only, so the user's own files survive.
  Delete "$LegacyDir\${OLD_ID}.bin.exe"
  Delete "$LegacyDir\${OLD_ID}.bin.exe.new"
  Delete "$LegacyDir\${OLD_ID}.bin.exe.old"
  Delete "$LegacyDir\${OLD_ID}.cmd"
  Delete "$LegacyDir\ytmd.ico"
  Delete "$LegacyDir\assets\ytmd.png"
  Delete "$LegacyDir\assets\ytmd_white.png"
  Delete "$LegacyDir\assets\ytmd_black.png"
  ${If} $LegacyDir != $INSTDIR
    !insertmacro DeleteInstalledFiles "$LegacyDir"
    !insertmacro RemoveInstalledDirs "$LegacyDir"
  ${EndIf}
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${OLD_ID}"
  DeleteRegKey HKCU "Software\${OLD_ID}"
FunctionEnd

Section "${APP_NAME}" SecMain
  SectionIn RO
  SetShellVarContext current
  InitPluginsDir
  ReadRegStr $OldInstallDir HKCU "Software\vyro" "InstallDir"
  ; The helper is inside the installer archive, not next to Setup.exe.
  ClearErrors
  File /oname=$PLUGINSDIR\vyro.exe "${PACKAGE_DIR}/vyro.exe"
  File /oname=$PLUGINSDIR\WebView2Loader.dll "${PACKAGE_DIR}/WebView2Loader.dll"
  IfErrors helper_extract_failed
  StrCpy $HelperExe "$PLUGINSDIR\vyro.exe"
  Call CheckInstallDir
  ; Check/close our running app before replacing files. On upgrade
  ; also check the previous install folder if it differs.
  StrCpy $TargetExe "$INSTDIR\vyro.exe"
  Call CheckRunningApp
  ${If} $OldInstallDir != ""
  ${AndIf} $OldInstallDir != $INSTDIR
    StrCpy $TargetExe "$OldInstallDir\vyro.exe"
    Call CheckRunningApp
    StrCpy $TargetExe "$INSTDIR\vyro.exe"
  ${EndIf}
  ReadRegStr $MagpiDir HKCU "Software\${MAGPI_ID}" "InstallDir"
  ${If} $MagpiDir != ""
    StrCpy $TargetExe "$MagpiDir\${MAGPI_ID}.exe"
    Call CheckRunningApp
    StrCpy $TargetExe "$INSTDIR\vyro.exe"
  ${EndIf}
  ReadRegStr $LegacyDir HKCU "Software\${OLD_ID}" "InstallDir"
  ${If} $LegacyDir != ""
    StrCpy $TargetExe "$LegacyDir\${OLD_ID}.bin.exe"
    Call CheckRunningApp
    StrCpy $TargetExe "$INSTDIR\vyro.exe"
  ${EndIf}
  ClearErrors
  CreateDirectory "$INSTDIR"
  IfErrors copy_failed
  SetOverwrite on
  ; Copy docs/assets first and the executable last, so a disk-full or permission
  ; failure before the executable leaves the previous app runnable. Never File /r:
  ; the explicit list matches what the uninstaller is allowed to delete.
  Delete "$INSTDIR\README-FIRST-TRY.txt"
  SetOutPath "$INSTDIR\assets\controls"
  ClearErrors
  File "${PACKAGE_DIR}/assets/controls/pause-button.png"
  File "${PACKAGE_DIR}/assets/controls/play-button.png"
  File "${PACKAGE_DIR}/assets/controls/play-next-button.png"
  File "${PACKAGE_DIR}/assets/controls/play-previous-button.png"
  IfErrors copy_failed
  SetOutPath "$INSTDIR\assets"
  ClearErrors
  File "${PACKAGE_DIR}/assets/vyro.png"
  File "${PACKAGE_DIR}/assets/vyro_white.png"
  File "${PACKAGE_DIR}/assets/vyro_black.png"
  File "${PACKAGE_DIR}/assets/tray.ico"
  File "${PACKAGE_DIR}/assets/tray-light.ico"
  File "${PACKAGE_DIR}/assets/trayTemplate.png"
  File "${PACKAGE_DIR}/assets/trayTemplate@2x.png"
  IfErrors copy_failed
  SetOutPath "$INSTDIR"
  ClearErrors
  File "${PACKAGE_DIR}/vyro.ico"
  File "${PACKAGE_DIR}/LICENSE"
  File "${PACKAGE_DIR}/THIRD-PARTY-NOTICES.txt"
  File "${PACKAGE_DIR}/README.md"
  File "${PACKAGE_DIR}/WINDOWS-README.txt"
  File "${PACKAGE_DIR}/WEBVIEW2-LICENSE.txt"
  File "${PACKAGE_DIR}/WEBVIEW2-NOTICE.txt"
  !if /FileExists "${PACKAGE_DIR}/BUILD-INFO.txt"
    File "${PACKAGE_DIR}/BUILD-INFO.txt"
  !endif
  !if /FileExists "${PACKAGE_DIR}/README-FIRST-TRY.txt"
    File "${PACKAGE_DIR}/README-FIRST-TRY.txt"
  !endif
  File "${PACKAGE_DIR}/Start Vyro (classic graphics).cmd"
  File "${PACKAGE_DIR}/WebView2Loader.dll"
  IfErrors copy_failed
  ClearErrors
  WriteUninstaller "$INSTDIR\uninstall.exe"
  IfErrors uninstaller_failed
  ; Stage the executable beside the old one and swap with a backup, so a failed
  ; extraction or rename restores the previous executable instead of truncating it.
  Delete "$INSTDIR\vyro.exe.new"
  Delete "$INSTDIR\vyro.exe.old"
  ClearErrors
  File /oname=vyro.exe.new "${PACKAGE_DIR}/vyro.exe"
  IfErrors copy_failed
  StrCpy $R5 "0"
  IfFileExists "$INSTDIR\vyro.exe" 0 exe_no_previous
    ClearErrors
    Rename "$INSTDIR\vyro.exe" "$INSTDIR\vyro.exe.old"
    IfErrors copy_failed
    StrCpy $R5 "1"
  exe_no_previous:
  ClearErrors
  Rename "$INSTDIR\vyro.exe.new" "$INSTDIR\vyro.exe"
  IfErrors exe_rename_failed
  Delete "$INSTDIR\vyro.exe.old"
  Goto exe_swap_done
  exe_rename_failed:
    ${If} $R5 == "1"
      Rename "$INSTDIR\vyro.exe.old" "$INSTDIR\vyro.exe"
    ${EndIf}
    Goto copy_failed
  exe_swap_done:

  ; Start clean so the fallback below can tell whether the helper wrote a shortcut.
  ; Removing first also gives an earlier install's files the present spelling.
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  CreateDirectory "$SMPROGRAMS\${APP_NAME}"
  ClearErrors
  nsExec::ExecToStack /TIMEOUT=15000 '"$INSTDIR\vyro.exe" --ytm-installer-install-shortcut'
  Pop $0
  Pop $1
  ${If} $0 != "0"
    ; A crashed helper prints nothing, so the exit code is always part of the reason.
    DetailPrint "Start-menu shortcut helper failed (exit $0): $1"
    ; Without the helper's shortcut, make a plain one (no AppUserModelID).
    IfFileExists "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" shortcut_exists
      CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\vyro.exe" "" "$INSTDIR\vyro.ico" 0
  shortcut_exists:
    IfSilent shortcut_failed_silent
    MessageBox MB_ICONEXCLAMATION "Setup could not set up the Start menu shortcut with the app identity (exit $0).$\r$\n$1$\r$\nThe app is installed. You can retry from Settings -> About." /SD IDOK
    Goto shortcut_done
  shortcut_failed_silent:
    SetErrorLevel 5
  shortcut_done:
  ${EndIf}
  CreateShortCut "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk" "$INSTDIR\uninstall.exe"
  ; Update an existing desktop shortcut on upgrade, even if the optional section is off.
  IfFileExists "$DESKTOP\${APP_NAME}.lnk" 0 no_desktop_update
    Delete "$DESKTOP\${APP_NAME}.lnk"
    CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\vyro.exe" "" "$INSTDIR\vyro.ico" 0
  no_desktop_update:

  ClearErrors
  WriteRegStr HKCU "Software\vyro" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\vyro" "Version" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\vyro.ico"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  IfErrors registry_failed
  Goto registry_written
registry_failed:
  DetailPrint "Could not write HKCU registry entries."
  MessageBox MB_ICONSTOP "Setup copied the app files but could not write its user registry entries. Run Setup again after closing programs that block the registry." /SD IDOK
  SetErrorLevel 6
registry_written:

  ; Upgrade with a changed folder: update our autostart and ytmd:// command if they
  ; pointed at the previous install; never touch a foreign handler or other Run value.
  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "vyro"
  ${If} $0 != ""
    StrCmp $0 '"$INSTDIR\vyro.exe"' autostart_done
    StrCmp $0 '"\\?\$INSTDIR\vyro.exe"' autostart_done
    ${If} $OldInstallDir != ""
      StrCmp $0 '"$OldInstallDir\vyro.exe"' autostart_update
      StrCmp $0 '"\\?\$OldInstallDir\vyro.exe"' autostart_update
      StrCmp $0 '"$OldInstallDir\vyro.cmd"' autostart_update
    ${EndIf}
    Goto autostart_done
  autostart_update:
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "vyro" '"$INSTDIR\vyro.exe"'
  autostart_done:
  ${EndIf}
  ReadRegStr $0 HKCU "Software\Classes\ytmd\shell\open\command" ""
  StrCmp $0 '"$INSTDIR\vyro.cmd" "%1"' protocol_update
  StrCmp $0 '"$INSTDIR\vyro.exe" "%1"' protocol_update
  StrCmp $0 '"\\?\$INSTDIR\vyro.exe" "%1"' protocol_update
  ${If} $OldInstallDir != ""
    StrCmp $0 '"$OldInstallDir\vyro.cmd" "%1"' protocol_update
    StrCmp $0 '"$OldInstallDir\vyro.exe" "%1"' protocol_update
    StrCmp $0 '"\\?\$OldInstallDir\vyro.exe" "%1"' protocol_update
  ${EndIf}
  Goto protocol_update_done
protocol_update:
  WriteRegStr HKCU "Software\Classes\ytmd\shell\open\command" "" '"$INSTDIR\vyro.exe" "%1"'
protocol_update_done:

  ; Upgrade with a changed folder: remove only our known files from the previous
  ; install folder (never a recursive delete; leave unrelated user files alone).
  ${If} $OldInstallDir != ""
  ${AndIf} $OldInstallDir != $INSTDIR
    IfFileExists "$OldInstallDir\vyro.exe" 0 old_cleanup_done
    !insertmacro DeleteInstalledFiles "$OldInstallDir"
    !insertmacro RemoveInstalledDirs "$OldInstallDir"
  ${EndIf}
old_cleanup_done:
  Call ReplaceEarlierBuild
  Goto install_done
helper_extract_failed:
  DetailPrint "Could not extract Setup helper files."
  MessageBox MB_ICONSTOP "Setup could not unpack its helper files. Check free disk space and folder permissions, then run Setup again." /SD IDOK
  SetErrorLevel 4
  Abort
copy_failed:
  DetailPrint "Could not copy the application files into $INSTDIR."
  MessageBox MB_ICONSTOP "Setup could not copy the application files into $INSTDIR. Check free disk space and permissions, then run Setup again." /SD IDOK
  SetErrorLevel 4
  Abort
uninstaller_failed:
  DetailPrint "Could not write the uninstaller into $INSTDIR."
  MessageBox MB_ICONSTOP "Setup could not create the uninstaller in $INSTDIR. Check permissions, then run Setup again." /SD IDOK
  SetErrorLevel 4
  Abort
install_done:
SectionEnd

Section /o "Desktop shortcut" SecDesktop
  CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\vyro.exe" "" "$INSTDIR\vyro.ico" 0
SectionEnd

Section /o "Register ytmd:// protocol handler (optional)" SecProtocol
  ; Remember a previous foreign handler so uninstall can restore
  ; it; never overwrite the remembered value with our own command on upgrade.
  ReadRegStr $0 HKCU "Software\Classes\ytmd\shell\open\command" ""
  StrCmp $0 '"$INSTDIR\vyro.cmd" "%1"' protocol_have_our_command
  StrCmp $0 '"$INSTDIR\vyro.exe" "%1"' protocol_have_our_command
  StrCmp $0 '"\\?\$INSTDIR\vyro.exe" "%1"' protocol_have_our_command
  ${If} $OldInstallDir != ""
    StrCmp $0 '"$OldInstallDir\vyro.cmd" "%1"' protocol_have_our_command
    StrCmp $0 '"$OldInstallDir\vyro.exe" "%1"' protocol_have_our_command
    StrCmp $0 '"\\?\$OldInstallDir\vyro.exe" "%1"' protocol_have_our_command
  ${EndIf}
  WriteRegStr HKCU "Software\vyro" "PreviousProtocolCommand" "$0"
  Goto protocol_write
  protocol_have_our_command:
  ; Keep any PreviousProtocolCommand recorded by the earlier install.
  protocol_write:
  WriteRegStr HKCU "Software\Classes\ytmd" "" "URL:ytmd Protocol"
  WriteRegStr HKCU "Software\Classes\ytmd" "URL Protocol" ""
  WriteRegStr HKCU "Software\Classes\ytmd\shell\open\command" "" '"$INSTDIR\vyro.exe" "%1"'
  WriteRegStr HKCU "Software\vyro" "ProtocolRegistered" "1"
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} "Install Vyro for the current user (no administrator rights)."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "Create a desktop shortcut."
  !insertmacro MUI_DESCRIPTION_TEXT ${SecProtocol} "Make Vyro handle ytmd:// links. Off by default; leave off to keep another app's handler."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  SetShellVarContext current
  SetOutPath "$TEMP"
  StrCpy $HelperExe "$INSTDIR\vyro.exe"
  StrCpy $TargetExe "$INSTDIR\vyro.exe"
  Call un.CheckRunningApp
  IfFileExists "$INSTDIR\vyro.exe" 0 no_shortcut_helper
  ClearErrors
  nsExec::ExecToStack /TIMEOUT=15000 '"$INSTDIR\vyro.exe" --ytm-installer-remove-shortcut'
  Pop $0
  Pop $1
  ${If} $0 != "0"
    DetailPrint "Shortcut helper removal failed ($0): $1; falling back to Delete."
    IfSilent shortcut_remove_failed_silent
    MessageBox MB_ICONEXCLAMATION "Could not remove the Start menu shortcut through the app; Setup will try to delete it directly." /SD IDOK
  shortcut_remove_failed_silent:
  ${EndIf}
no_shortcut_helper:
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  Delete "$DESKTOP\${APP_NAME}.lnk"
  ; Remove the login item only if it still points at this install.
  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "vyro"
  ${If} $0 != ""
    StrCmp $0 '"$INSTDIR\vyro.exe"' autostart_ours
    StrCmp $0 '"\\?\$INSTDIR\vyro.exe"' autostart_ours
    StrCmp $0 '"$INSTDIR\vyro.cmd"' autostart_ours
    Goto autostart_done
  autostart_ours:
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "vyro"
  autostart_done:
  ${EndIf}
  ; Restore/remove ytmd:// only when the registered command still points at this install.
  ReadRegStr $0 HKCU "Software\Classes\ytmd\shell\open\command" ""
  StrCmp $0 '"$INSTDIR\vyro.cmd" "%1"' protocol_ours
  StrCmp $0 '"$INSTDIR\vyro.exe" "%1"' protocol_ours
  StrCmp $0 '"\\?\$INSTDIR\vyro.exe" "%1"' protocol_ours
  Goto protocol_done
  protocol_ours:
  ReadRegStr $1 HKCU "Software\vyro" "PreviousProtocolCommand"
  StrCmp $1 "" 0 restore_protocol
    DeleteRegKey HKCU "Software\Classes\ytmd"
    Goto protocol_done
  restore_protocol:
    WriteRegStr HKCU "Software\Classes\ytmd\shell\open\command" "" "$1"
  protocol_done:
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  DeleteRegKey HKCU "Software\vyro"
  MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "Also delete your Vyro settings and cache in %APPDATA%\VYRO and %LOCALAPPDATA%\VYRO? Choose No to keep your settings." /SD IDNO IDNO keep_user_data
    RMDir /r "$APPDATA\VYRO"
    RMDir /r "$LOCALAPPDATA\VYRO"
  keep_user_data:
  ; Explicit file list, never RMDir /r on $INSTDIR: a user-chosen folder may contain
  ; unrelated files. Directories are removed only when empty.
  !insertmacro DeleteInstalledFiles "$INSTDIR"
  !insertmacro RemoveInstalledDirs "$INSTDIR"
SectionEnd
