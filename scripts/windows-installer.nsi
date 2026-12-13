Target x86-unicode
Unicode true
RequestExecutionLevel user
CRCCheck force
SetCompressor /SOLID lzma
SetDatablockOptimize on
ShowInstDetails show
ShowUninstDetails show

!include "MUI2.nsh"
!include "x64.nsh"
!include "WinVer.nsh"

!ifndef APP_EDITION
  !error "Provide APP_EDITION (darkmode or lightweight)"
!endif
!ifndef APP_TITLE
  !error "Provide APP_TITLE (Darkmode or Lightweight)"
!endif
!ifndef APP_EXE
  !error "Provide APP_EXE"
!endif
!ifndef APP_VERSION
  !error "Provide APP_VERSION"
!endif
!ifndef APP_KIB
  !error "Provide APP_KIB as an integer"
!endif
!ifndef PAYLOAD_APP
  !error "Provide the native absolute PAYLOAD_APP filename"
!endif
!ifndef PAYLOAD_LICENSE
  !error "Provide the native absolute PAYLOAD_LICENSE filename"
!endif
!ifndef PAYLOAD_PROJECT_NOTICE
  !error "Provide the native absolute PAYLOAD_PROJECT_NOTICE filename"
!endif
!ifndef PAYLOAD_RUST_NOTICE
  !error "Provide the native absolute PAYLOAD_RUST_NOTICE filename"
!endif
!ifndef PAYLOAD_RUST_STD
  !error "Provide the native absolute PAYLOAD_RUST_STD filename"
!endif
!ifndef PAYLOAD_NSIS_NOTICE
  !error "Provide the native absolute PAYLOAD_NSIS_NOTICE filename"
!endif
!ifndef SETUP_EXE
  !error "Provide SETUP_EXE"
!endif

!define PRODUCT "${APP_TITLE} (Rust)"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\FreeHand.${APP_TITLE}.Rust"
!define IDENTITY "FreeHand.${APP_TITLE}.Rust"
!define MENU_LINK "FreeHand ${PRODUCT}.lnk"

Name "${PRODUCT}"
OutFile "${SETUP_EXE}"
InstallDir "$LOCALAPPDATA\Programs\FreeHand\${APP_TITLE} Rust"
BrandingText "FreeHand · ${PRODUCT}"
VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName" "${PRODUCT}"
VIAddVersionKey /LANG=1033 "FileDescription" "${PRODUCT} per-user installer for Windows x64"
VIAddVersionKey /LANG=1033 "FileVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "FreeHand license: Microsoft Corporation"
VIAddVersionKey /LANG=1033 "OriginalFilename" "${APP_EDITION}-rust-windows-x64-setup.exe"

!define MUI_ABORTWARNING
!define MUI_WELCOMEPAGE_TEXT "Installs ${PRODUCT} for your Windows account. No administrator access, PATH changes, or downloads.$\r$\n$\r$\nGit for Windows (Git Bash) is needed to run shell commands. Your application data is not changed."
!define MUI_FINISHPAGE_NOAUTOCLOSE
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Var SetupMutex
Var SetupFailure

; Never install through junctions/symlinks in the two package-owned locations.
; On success, leave the original attributes in $7 (-1 for absent).
; Fixed setup exit levels are decoded by the ordinary-user CI launcher.
; The uninstaller keeps its original generic code; NSIS does not propagate
; the temporary uninstall worker's code to its caller.
!macro CheckDirectory Path Failure
  System::Call 'kernel32::GetFileAttributesW(w "${Path}") i .r7'
  ${If} $7 != -1
    IntOp $8 $7 & 0x410
    ; IntOp renders decimal; use an integer comparison for the hex mask.
    ${If} $8 <> 0x10
      MessageBox MB_OK|MB_ICONSTOP "Setup will not use this location because it is not an ordinary directory:$\r$\n${Path}" /SD IDOK
      SetErrorLevel ${Failure}
      Abort
    ${EndIf}
  ${EndIf}
!macroend

!macro RequireProfile Invalid Missing
  !insertmacro CheckDirectory "$LOCALAPPDATA" ${Invalid}
  ${If} $7 = -1
    MessageBox MB_OK|MB_ICONSTOP "This account's local application directory is not available." /SD IDOK
    SetErrorLevel ${Missing}
    Abort
  ${EndIf}
!macroend

!macro EnterSetup Unavailable Busy
  System::Call 'kernel32::SetLastError(i 0)'
  System::Call 'kernel32::CreateMutexW(p0,i0,w "Local\${IDENTITY}.Setup") p .r0 ?e'
  Pop $1
  ${If} $0 = 0
    MessageBox MB_OK|MB_ICONSTOP "Setup could not acquire its exclusive installation lock." /SD IDOK
    SetErrorLevel ${Unavailable}
    Abort
  ${ElseIf} $1 = 183
    MessageBox MB_OK|MB_ICONSTOP "Another ${PRODUCT} installer or uninstaller is already running." /SD IDOK
    SetErrorLevel ${Busy}
    Abort
  ${EndIf}
  StrCpy $SetupMutex $0
!macroend

!macro LeaveSetup
  ${If} $SetupMutex != ""
    System::Call 'kernel32::CloseHandle(p $SetupMutex)'
  ${EndIf}
!macroend

!macro RemoveNoticeFiles
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\THIRD_PARTY_NOTICES.md"
  Delete "$INSTDIR\RUST-THIRD-PARTY-NOTICES.txt"
  Delete "$INSTDIR\RUST-STANDARD-LIBRARY-COPYRIGHT.html"
  Delete "$INSTDIR\NSIS-COPYING.txt"
!macroend

Function .onInit
  SetShellVarContext current
  ${IfNot} ${AtLeastWin10}
    MessageBox MB_OK|MB_ICONSTOP "${PRODUCT} requires Windows 10 or later on an x64 PC." /SD IDOK
    SetErrorLevel 20
    Abort
  ${EndIf}
  ${IfNot} ${IsNativeAMD64}
    MessageBox MB_OK|MB_ICONSTOP "${PRODUCT} requires Windows 10 or later on an x64 PC." /SD IDOK
    SetErrorLevel 21
    Abort
  ${EndIf}
  SetRegView 64
  !insertmacro RequireProfile 22 23
  !insertmacro EnterSetup 24 25
  StrCpy $INSTDIR "$LOCALAPPDATA\Programs\FreeHand\${APP_TITLE} Rust"
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs" 26
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs\FreeHand" 27
  !insertmacro CheckDirectory "$INSTDIR" 28
  ${If} $7 != -1
    MessageBox MB_OK|MB_ICONSTOP "Install folder already exists:$\r$\n$INSTDIR$\r$\n$\r$\nUninstall the existing ${PRODUCT} from Settings first, or move any unrelated files out of that folder yourself. Setup will not overwrite it." /SD IDOK
    SetErrorLevel 29
    Abort
  ${EndIf}
  ClearErrors
  EnumRegValue $0 HKCU "${UNINSTALL_KEY}" 0
  ${If} $0 != ""
    MessageBox MB_OK|MB_ICONSTOP "An existing ${PRODUCT} registration was found. Uninstall it from Settings before proceeding." /SD IDOK
    SetErrorLevel 30
    Abort
  ${EndIf}
  IfFileExists "$SMPROGRAMS\${MENU_LINK}" 0 +4
    MessageBox MB_OK|MB_ICONSTOP "A Start menu shortcut with the same name already exists. Setup will not overwrite it." /SD IDOK
    SetErrorLevel 31
    Abort
FunctionEnd

Function .onGUIEnd
  !insertmacro LeaveSetup
FunctionEnd

Section "Install ${PRODUCT}"
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs" 26
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs\FreeHand" 27
  ClearErrors
  CreateDirectory "$LOCALAPPDATA\Programs\FreeHand"
  IfErrors failed_parent
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs" 26
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs\FreeHand" 27
  ; Unlike regular CreateDirectory, this fails if the package folder appeared
  ; between the preflight and the user's confirmation.
  System::Call 'kernel32::CreateDirectoryW(w "$INSTDIR",p0) i .r0'
  StrCmp $0 0 failed_edition

  ClearErrors
  SetOutPath "$INSTDIR"
  File "/oname=${APP_EXE}" "${PAYLOAD_APP}"
  File "/oname=LICENSE" "${PAYLOAD_LICENSE}"
  File "/oname=THIRD_PARTY_NOTICES.md" "${PAYLOAD_PROJECT_NOTICE}"
  File "/oname=RUST-THIRD-PARTY-NOTICES.txt" "${PAYLOAD_RUST_NOTICE}"
  File "/oname=RUST-STANDARD-LIBRARY-COPYRIGHT.html" "${PAYLOAD_RUST_STD}"
  File "/oname=NSIS-COPYING.txt" "${PAYLOAD_NSIS_NOTICE}"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  IfErrors failed_files

  ; Apps & Features contains only a per-user entry for this exact edition.
  ClearErrors
  WriteRegStr HKCU "${UNINSTALL_KEY}" "PackageIdentity" "${IDENTITY}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${PRODUCT}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$\"$INSTDIR\${APP_EXE}$\""
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" "$\"$INSTDIR\Uninstall.exe$\""
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" "$\"$INSTDIR\Uninstall.exe$\" /S"
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" ${APP_KIB}
  IfErrors failed_registration

  ; Open the CLI from the user's directory, not the install folder.
  ClearErrors
  SetOutPath "$PROFILE"
  IfFileExists "$SMPROGRAMS\${MENU_LINK}" late_shortcut
  CreateShortcut "$SMPROGRAMS\${MENU_LINK}" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0 SW_SHOWNORMAL "" "FreeHand ${PRODUCT}"
  IfErrors failed_shortcut
  Goto installed

failed_parent:
  StrCpy $SetupFailure 32
  Goto failed_to_create
failed_edition:
  StrCpy $SetupFailure 33
  Goto failed_to_create
failed_shortcut:
  StrCpy $SetupFailure 37
  Delete "$SMPROGRAMS\${MENU_LINK}"
  Goto rollback_registration
late_shortcut:
  StrCpy $SetupFailure 36
  Goto rollback_registration
failed_registration:
  StrCpy $SetupFailure 35
rollback_registration:
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  Goto rollback_payload
failed_files:
  StrCpy $SetupFailure 34
rollback_payload:
  SetOutPath "$TEMP"
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\Uninstall.exe"
  !insertmacro RemoveNoticeFiles
  RMDir "$INSTDIR"
failed_to_create:
  MessageBox MB_OK|MB_ICONSTOP "${PRODUCT} could not be installed. Close any running copy and check that your account can write to the installation folder." /SD IDOK
  SetErrorLevel $SetupFailure
  Abort
installed:
SectionEnd

Function un.onInit
  SetShellVarContext current
  SetRegView 64
  !insertmacro RequireProfile 1 1
  ; The uninstaller launcher supplies this path to its temporary worker.
  ; Never delete files if an alternate /_? path or registry entry is supplied.
  StrCmp "$INSTDIR" "$LOCALAPPDATA\Programs\FreeHand\${APP_TITLE} Rust" 0 unexpected_location
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs" 1
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs\FreeHand" 1
  !insertmacro CheckDirectory "$INSTDIR" 1
  ${If} $7 = -1
    Goto unexpected_location
  ${EndIf}
  ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "PackageIdentity"
  StrCmp $0 "${IDENTITY}" 0 unexpected_location
  ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "InstallLocation"
  StrCmp $0 "$INSTDIR" checked_location unexpected_location
unexpected_location:
  MessageBox MB_OK|MB_ICONSTOP "Uninstallation is only allowed from this edition's registered per-user installation." /SD IDOK
  SetErrorLevel 1
  Abort
checked_location:
FunctionEnd

Function un.onGUIEnd
  !insertmacro LeaveSetup
FunctionEnd

Section "Uninstall"
  !insertmacro EnterSetup 1 1
  !insertmacro RequireProfile 1 1
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs" 1
  !insertmacro CheckDirectory "$LOCALAPPDATA\Programs\FreeHand" 1
  !insertmacro CheckDirectory "$INSTDIR" 1
  SetOutPath "$TEMP"
  IfFileExists "$INSTDIR\${APP_EXE}" 0 removed_app
  ClearErrors
  Delete "$INSTDIR\${APP_EXE}"
  IfErrors app_in_use
removed_app:
  ClearErrors
  !insertmacro RemoveNoticeFiles
  IfErrors cleanup_failed
  ClearErrors
  Delete "$SMPROGRAMS\${MENU_LINK}"
  IfErrors cleanup_failed
  ClearErrors
  Delete "$INSTDIR\Uninstall.exe"
  IfErrors cleanup_failed
  ClearErrors
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  IfErrors cleanup_failed
  ; Do not delete the directory if the user left any unrelated files in it.
  RMDir "$INSTDIR"
  Goto uninstalled
app_in_use:
  MessageBox MB_OK|MB_ICONSTOP "Close all running copies of ${PRODUCT}, then retry uninstallation." /SD IDOK
  SetErrorLevel 1
  Abort
cleanup_failed:
  MessageBox MB_OK|MB_ICONSTOP "Uninstallation could not remove all setup files. Close any open installer files and retry." /SD IDOK
  SetErrorLevel 1
  Abort
uninstalled:
SectionEnd
