; Per-user installer: no administrator rights, nothing outside %LOCALAPPDATA% and
; the user's PATH. Build: makensis -DVERSION=x.y.z kanguro.nsi
Unicode true
!include MUI2.nsh
!ifndef VERSION
  !define VERSION "0.0.0"
!endif
Name "Kanguro ${VERSION}"
OutFile "kanguro-setup.exe"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Kanguro"
SetCompressor /SOLID lzma
!define KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Kanguro"
!define MUI_ICON "kanguro.ico"
!define MUI_UNICON "kanguro.ico"
!insertmacro MUI_PAGE_LICENSE "..\..\LICENSE"
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_TEXT "Open a new terminal and try:$\r$\n$\r$\nkanguro run --rm alpine echo hello$\r$\n$\r$\nThe first command prepares a small Linux machine in WSL 2. Your other WSL distributions and Docker are not touched."
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Spanish"

Section
  SetOutPath "$INSTDIR"
  File "kanguro.exe"
  File "kanguro-wsl-rootfs.tar.gz"
  File "path.ps1"
  File "kanguro.ico"
  nsExec::ExecToLog 'powershell -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\path.ps1" add "$INSTDIR"'
  Pop $0
  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKCU "${KEY}" "DisplayName" "Kanguro"
  WriteRegStr HKCU "${KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${KEY}" "DisplayIcon" "$INSTDIR\kanguro.ico"
  WriteRegStr HKCU "${KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${KEY}" "NoModify" 1
SectionEnd

LangString Q ${LANG_ENGLISH} "Also delete the Linux machine, WITH every container, image and volume in it?$\r$\n$\r$\nChoose No to keep your data; installing Kanguro again brings it back."
LangString Q ${LANG_SPANISH} "¿Borrar también la máquina Linux, CON todos sus contenedores, imágenes y volúmenes?$\r$\n$\r$\nElige No para conservar tus datos; al instalar Kanguro de nuevo vuelven."

Section "Uninstall"
  nsExec::ExecToLog '"$INSTDIR\kanguro.exe" machine autostart off'
  Pop $0
  MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "$(Q)" /SD IDNO IDNO keep
    nsExec::ExecToLog '"$INSTDIR\kanguro.exe" machine remove --yes'
    Pop $0
    RMDir /r "$INSTDIR\machine"
  keep:
  nsExec::ExecToLog 'powershell -NoProfile -ExecutionPolicy Bypass -File "$INSTDIR\path.ps1" remove "$INSTDIR"'
  Pop $0
  Delete "$INSTDIR\kanguro.exe"
  Delete "$INSTDIR\kanguro-wsl-rootfs.tar.gz"
  Delete "$INSTDIR\path.ps1"
  Delete "$INSTDIR\kanguro.ico"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR" ; only when empty: the machine's disk may stay
  DeleteRegKey HKCU "${KEY}"
SectionEnd
