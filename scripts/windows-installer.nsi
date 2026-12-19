!include "MUI2.nsh"

!ifndef VERSION
  !define VERSION "0.0.0"
!endif

Name "Handcraft ${VERSION}"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "Handcraft"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "Handcraft setup"
VIAddVersionKey "LegalCopyright" "Copyright (c) Handcraft Contributors"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\Handcraft"
RequestExecutionLevel user

!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\handcraft.exe"
!define MUI_FINISHPAGE_RUN_PARAMETERS "--after-install"
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "Install"
    SetOutPath "$INSTDIR"
    File /r "${STAGE_DIR}\*.*"
    WriteUninstaller "$INSTDIR\Uninstall.exe"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Handcraft" '"$INSTDIR\handcraft.exe" --tray'
SectionEnd

Section "Uninstall"
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Handcraft"
    RMDir /r "$INSTDIR"

    MessageBox MB_YESNO|MB_ICONQUESTION "Also delete downloaded models and cache?" /SD IDNO IDNO skip_data
    RMDir /r "$APPDATA\handcraft\Handcraft"
    RMDir /r "$LOCALAPPDATA\handcraft\Handcraft"
skip_data:
SectionEnd
