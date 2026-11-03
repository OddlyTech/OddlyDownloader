; This template is compiled only with generated, verified payload.nsh inputs.
Unicode true
RequestExecutionLevel user
ManifestDPIAware true
SetCompressor /FINAL zlib
SetDatablockOptimize on
CRCCheck on

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "x64.nsh"
!include "payload.nsh"

!define OD_REGKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\com.oddlydownloader.app"
!define OD_MARKER ".oddlydownloader-install.ini"
Name "$(OD_PRODUCT_NAME)"
OutFile "oddlydownloader-nsis.exe"
InstallDir "$LOCALAPPDATA\Programs\OddlyDownloader"
ShowInstDetails show
ShowUninstDetails show
VIProductVersion "${OD_NUMERIC_VERSION}"

!define MUI_CUSTOMFUNCTION_ABORT OnUserAbort
!insertmacro MUI_PAGE_WELCOME
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE ValidateDirectoryPage
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro OD_LANGUAGES

Var CheckPath
Var ErrorText
Var MutexHandle
Var Upgrade
Var BackupDir
Var BackupOwned
Var Touched
Var Published
Var RollbackFailed
Var RegistryTouched
Var DirectoryExists
Var RegistryDeleteFailed

; Check each ancestor, including missing leaf paths, before touching a file.
!macro OD_COMMON_FUNCTIONS PREFIX
Function ${PREFIX}CheckPath
  StrCpy $0 "$CheckPath"
  StrCpy $1 $0 2 1
  StrCmp $1 ":\" 0 invalid_path
  GetFullPathName $1 "$0"
  StrCmp $0 $1 0 invalid_path
  path_parent:
    StrLen $1 $0
    ${If} $1 > 3
      StrCpy $2 $0 1 -1
      StrCmp $2 "." invalid_path
      StrCmp $2 " " invalid_path
    ${EndIf}
    System::Call 'kernel32::GetFileAttributesW(w r0) i.r1 ?e'
    Pop $2
    ${If} $1 == -1
      ${If} $2 != 2
      ${AndIf} $2 != 3
        Goto invalid_path
      ${EndIf}
    ${Else}
      IntOp $2 $1 & 0x400
      ${If} $2 != 0
        Goto invalid_path
      ${EndIf}
    ${EndIf}
    StrLen $1 $0
    ${If} $1 <= 3
      ClearErrors
      Return
    ${EndIf}
    ${GetParent} "$0" $2
    StrCmp $0 $2 invalid_path
    StrCpy $0 $2
    StrLen $1 $0
    ${If} $1 == 2
      StrCpy $0 "$0\"
    ${EndIf}
    Goto path_parent
  invalid_path:
    SetErrors
FunctionEnd

Function ${PREFIX}CheckRegularFile
  Call ${PREFIX}CheckPath
  IfErrors regular_failed
  System::Call 'kernel32::GetFileAttributesW(w "$CheckPath") i.r0 ?e'
  Pop $1
  ${If} $0 == -1
    ${If} $1 != 2
    ${AndIf} $1 != 3
      Goto regular_failed
    ${EndIf}
    ClearErrors
    Return
  ${EndIf}
  IntOp $1 $0 & 0x10
  ${If} $1 != 0
    Goto regular_failed
  ${EndIf}
  ; GENERIC_WRITE detects mapped executable images and non-writable files.
  System::Call 'kernel32::CreateFileW(w "$CheckPath", i 0x40000000, i 7, p 0, i 3, i 0, p 0) p.r0'
  ${If} $0 == -1
    StrCpy $ErrorText "$(OD_BUSY)"
    Goto regular_failed
  ${EndIf}
  System::Call 'kernel32::CloseHandle(p r0)'
  ClearErrors
  Return
  regular_failed:
    SetErrors
FunctionEnd

Function ${PREFIX}ValidateOwnership
  StrCpy $ErrorText "$(OD_INVALID_DIRECTORY)"
  StrCpy $CheckPath "$INSTDIR\${OD_MARKER}"
  Call ${PREFIX}CheckRegularFile
  IfErrors ownership_failed
  ReadRegStr $0 HKCU "${OD_REGKEY}" "ProductId"
  StrCmp $0 "com.oddlydownloader.app" 0 ownership_failed
  ReadRegStr $0 HKCU "${OD_REGKEY}" "InstallLocation"
  StrCmp $0 "$INSTDIR" 0 ownership_failed
  ReadRegStr $0 HKCU "${OD_REGKEY}" "Target"
  StrCmp $0 "x86_64-pc-windows-msvc" 0 ownership_failed
  ReadINIStr $0 "$INSTDIR\${OD_MARKER}" "Install" "Product"
  StrCmp $0 "com.oddlydownloader.app" 0 ownership_failed
  ReadINIStr $0 "$INSTDIR\${OD_MARKER}" "Install" "Target"
  StrCmp $0 "x86_64-pc-windows-msvc" 0 ownership_failed
  ReadRegStr $0 HKCU "${OD_REGKEY}" "Build"
  StrLen $1 $0
  StrCmp $1 64 0 ownership_failed
  ReadINIStr $1 "$INSTDIR\${OD_MARKER}" "Install" "Build"
  StrCmp $0 $1 0 ownership_failed
  ReadRegStr $0 HKCU "${OD_REGKEY}" "DisplayVersion"
  StrCmp $0 "" ownership_failed
  ReadINIStr $1 "$INSTDIR\${OD_MARKER}" "Install" "Version"
  StrCmp $0 $1 0 ownership_failed
  ClearErrors
  Return
  ownership_failed:
    SetErrors
FunctionEnd

Function ${PREFIX}AcquireMutex
  System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Local\com.oddlydownloader.installer") p.r0 ?e'
  Pop $1
  StrCpy $MutexHandle $0
  ${If} $MutexHandle == 0
  ${OrIf} $1 == 183
    MessageBox MB_OK|MB_ICONSTOP "$(OD_BUSY)"
    Abort
  ${EndIf}
FunctionEnd
!macroend
!insertmacro OD_COMMON_FUNCTIONS ""
!insertmacro OD_COMMON_FUNCTIONS "un."

Function ValidateDirectory
  StrCpy $ErrorText "$(OD_INVALID_DIRECTORY)"
  StrCpy $Upgrade 0
  StrLen $0 $INSTDIR
  ${If} $0 < 4
  ${OrIf} $0 > ${OD_MAX_ROOT}
    Goto directory_failed
  ${EndIf}
  StrCpy $CheckPath "$INSTDIR"
  Call CheckPath
  IfErrors directory_failed
  System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR") i.r0'
  StrCpy $DirectoryExists 0
  ${If} $0 != -1
    StrCpy $DirectoryExists 1
    IntOp $1 $0 & 0x10
    ${If} $1 == 0
      Goto directory_failed
    ${EndIf}
  ${EndIf}
  ; An existing but unrecognized registration is never overwritten.
  System::Call 'advapi32::RegOpenKeyExW(p 0x80000001, w "${OD_REGKEY}", i 0, i 0x20119, *p.r0) i.r1'
  ${If} $1 == 0
    System::Call 'advapi32::RegCloseKey(p r0)'
    Call ValidateOwnership
    IfErrors directory_failed
    StrCpy $Upgrade 1
  ${ElseIf} $1 == 2
    ; New installations accept an absent or completely empty directory.
    ${If} $DirectoryExists == 0
      Goto directory_empty
    ${EndIf}
    ClearErrors
    FindFirst $0 $1 "$INSTDIR\*"
    IfErrors directory_failed
    directory_next:
      StrCmp $1 "" directory_close
      StrCmp $1 "." directory_continue
      StrCmp $1 ".." directory_continue
      FindClose $0
      Goto directory_failed
    directory_continue:
      FindNext $0 $1
      Goto directory_next
    directory_close:
      FindClose $0
  ${Else}
    Goto directory_failed
  ${EndIf}
  directory_empty:
    ClearErrors
    Return
  directory_failed:
    SetErrors
FunctionEnd

Function ValidateDirectoryPage
  GetFullPathName $INSTDIR "$INSTDIR"
  Call ValidateDirectory
  ${If} ${Errors}
    MessageBox MB_OK|MB_ICONSTOP "$ErrorText"
    Abort
  ${EndIf}
FunctionEnd

!macro OD_CHECK_FILE INDEX NAME SOURCE KEY
  StrCpy $CheckPath "$INSTDIR\${NAME}"
  Call CheckRegularFile
  IfErrors install_failed
  IfFileExists "$INSTDIR\${NAME}" 0 checked_${INDEX}
  ${If} $Upgrade != 1
    Goto install_failed
  ${EndIf}
  ReadINIStr $0 "$INSTDIR\${OD_MARKER}" "Files" "${KEY}"
  StrCmp $0 "1" 0 install_failed
  checked_${INDEX}:
!macroend

!macro OD_PUBLISH_FILE INDEX NAME SOURCE KEY
  ; Copy to our exclusive backup directory first, then publish with a no-clobber rename.
  StrCpy $CheckPath "$BackupDir\${SOURCE}.new"
  Call CheckPath
  IfErrors install_failed
  System::Call 'kernel32::CopyFileW(w "$PLUGINSDIR\payload\${SOURCE}", w "$BackupDir\${SOURCE}.new", i 1) i.r0'
  ${If} $0 != 1
    Goto install_failed
  ${EndIf}
  StrCpy $CheckPath "$INSTDIR\${NAME}"
  Call CheckRegularFile
  IfErrors install_failed
  ${GetParent} "$CheckPath" $0
  ClearErrors
  CreateDirectory "$0"
  IfErrors install_failed
  Call CheckPath
  IfErrors install_failed
  IfFileExists "$INSTDIR\${NAME}" 0 publish_${INDEX}
  ${If} $Upgrade != 1
    Goto install_failed
  ${EndIf}
  ReadINIStr $0 "$INSTDIR\${OD_MARKER}" "Files" "${KEY}"
  StrCmp $0 "1" 0 install_failed
  ClearErrors
  Rename "$INSTDIR\${NAME}" "$BackupDir\${SOURCE}.old"
  IfErrors install_failed
  publish_${INDEX}:
    IntOp $Touched ${INDEX} + 1
    ClearErrors
    Rename "$BackupDir\${SOURCE}.new" "$INSTDIR\${NAME}"
    IfErrors install_failed
    IntOp $Published ${INDEX} + 1
!macroend

!macro OD_ROLLBACK_FILE INDEX NAME SOURCE KEY
  ${If} $Touched > ${INDEX}
    StrCpy $CheckPath "$INSTDIR\${NAME}"
    Call CheckPath
    IfErrors rollback_failed_${INDEX}
    StrCpy $CheckPath "$BackupDir\${SOURCE}.old"
    Call CheckPath
    IfErrors rollback_failed_${INDEX}
    ${If} $Published > ${INDEX}
      IfFileExists "$INSTDIR\${NAME}" 0 rollback_restore_${INDEX}
      ClearErrors
      Delete "$INSTDIR\${NAME}"
      IfErrors rollback_failed_${INDEX}
    ${EndIf}
    rollback_restore_${INDEX}:
    IfFileExists "$BackupDir\${SOURCE}.old" 0 rollback_done_${INDEX}
    ClearErrors
    Rename "$BackupDir\${SOURCE}.old" "$INSTDIR\${NAME}"
    IfErrors rollback_failed_${INDEX}
    Goto rollback_done_${INDEX}
    rollback_failed_${INDEX}:
      StrCpy $RollbackFailed 1
    rollback_done_${INDEX}:
  ${EndIf}
!macroend

!macro OD_CLEAN_BACKUP_FILE INDEX NAME SOURCE KEY
  StrCpy $CheckPath "$BackupDir\${SOURCE}.old"
  Call CheckPath
  IfErrors cleanup_failed_${INDEX}
  IfFileExists "$BackupDir\${SOURCE}.old" 0 cleanup_done_${INDEX}
  ClearErrors
  Delete "$BackupDir\${SOURCE}.old"
  IfErrors cleanup_failed_${INDEX} cleanup_done_${INDEX}
  cleanup_failed_${INDEX}:
    StrCpy $RollbackFailed 1
  cleanup_done_${INDEX}:
!macroend

!macro OD_CLEAN_STAGED_FILE INDEX NAME SOURCE KEY
  StrCpy $CheckPath "$BackupDir\${SOURCE}.new"
  Call CheckPath
  IfErrors staged_failed_${INDEX}
  IfFileExists "$BackupDir\${SOURCE}.new" 0 staged_done_${INDEX}
  ClearErrors
  Delete "$BackupDir\${SOURCE}.new"
  IfErrors staged_failed_${INDEX} staged_done_${INDEX}
  staged_failed_${INDEX}:
    StrCpy $RollbackFailed 1
  staged_done_${INDEX}:
!macroend

!macro OD_UNINSTALL_FILE INDEX NAME SOURCE KEY
  StrCpy $CheckPath "$INSTDIR\${NAME}"
  Call un.CheckPath
  IfErrors uninstall_failed
  IfFileExists "$INSTDIR\${NAME}" 0 uninstalled_${INDEX}
  ClearErrors
  Delete "$INSTDIR\${NAME}"
  IfErrors uninstall_failed
  uninstalled_${INDEX}:
!macroend

; Snapshot only our values; unknown values in the same key are left alone.
!macro OD_REGISTRY_VALUES ACTION
  !insertmacro ${ACTION} "ProductId" Str
  !insertmacro ${ACTION} "Target" Str
  !insertmacro ${ACTION} "Build" Str
  !insertmacro ${ACTION} "InstallLocation" Str
  !insertmacro ${ACTION} "DisplayName" Str
  !insertmacro ${ACTION} "DisplayVersion" Str
  !insertmacro ${ACTION} "Publisher" Str
  !insertmacro ${ACTION} "DisplayIcon" Str
  !insertmacro ${ACTION} "UninstallString" Str
  !insertmacro ${ACTION} "NoModify" DWORD
  !insertmacro ${ACTION} "NoRepair" DWORD
  !insertmacro ${ACTION} "EstimatedSize" DWORD
  !insertmacro ${ACTION} "InstallerLanguage" DWORD
!macroend

!macro OD_SAVE_REG NAME TYPE
  ClearErrors
  ReadReg${TYPE} $0 HKCU "${OD_REGKEY}" "${NAME}"
  ${If} ${Errors}
    ClearErrors
    WriteINIStr "$PLUGINSDIR\registry.ini" "Present" "${NAME}" "0"
  ${Else}
    ClearErrors
    WriteINIStr "$PLUGINSDIR\registry.ini" "Present" "${NAME}" "1"
    IfErrors registry_snapshot_failed
    WriteINIStr "$PLUGINSDIR\registry.ini" "Values" "${NAME}" "$0"
  ${EndIf}
  IfErrors registry_snapshot_failed
!macroend

!macro OD_RESTORE_REG NAME TYPE
  ReadINIStr $0 "$PLUGINSDIR\registry.ini" "Present" "${NAME}"
  ${If} $0 == "1"
    ReadINIStr $0 "$PLUGINSDIR\registry.ini" "Values" "${NAME}"
    ClearErrors
    WriteReg${TYPE} HKCU "${OD_REGKEY}" "${NAME}" "$0"
  ${Else}
    ClearErrors
    DeleteRegValue HKCU "${OD_REGKEY}" "${NAME}"
  ${EndIf}
  ${If} ${Errors}
    StrCpy $RollbackFailed 1
  ${EndIf}
!macroend

!macro OD_DELETE_REG NAME TYPE
  ClearErrors
  ReadReg${TYPE} $0 HKCU "${OD_REGKEY}" "${NAME}"
  ${IfNot} ${Errors}
    ClearErrors
    DeleteRegValue HKCU "${OD_REGKEY}" "${NAME}"
    ${If} ${Errors}
      StrCpy $RegistryDeleteFailed 1
    ${EndIf}
  ${EndIf}
!macroend

Function SaveRegistry
  !insertmacro OD_REGISTRY_VALUES OD_SAVE_REG
  ClearErrors
  Return
  registry_snapshot_failed:
    SetErrors
FunctionEnd

Function un.SaveRegistry
  !insertmacro OD_REGISTRY_VALUES OD_SAVE_REG
  ClearErrors
  Return
  registry_snapshot_failed:
    SetErrors
FunctionEnd

Function un.RestoreRegistry
  !insertmacro OD_REGISTRY_VALUES OD_RESTORE_REG
FunctionEnd

Function Rollback
  StrCpy $RollbackFailed 0
  ${If} $BackupOwned == 1
    !insertmacro OD_ROLLBACK
    !insertmacro OD_CLEAN_STAGED
    ${If} $RollbackFailed == 0
      StrCpy $CheckPath "$BackupDir"
      Call CheckPath
      ${If} ${Errors}
        StrCpy $RollbackFailed 1
        Goto rollback_cleanup_done
      ${EndIf}
      RMDir "$BackupDir"
      !insertmacro OD_REMOVE_EMPTY_DIRECTORIES ""
      StrCpy $CheckPath "$INSTDIR"
      Call CheckPath
      IfErrors rollback_cleanup_done
      RMDir "$INSTDIR"
    ${EndIf}
  ${EndIf}
  rollback_cleanup_done:
  ${If} $RegistryTouched == 1
    !insertmacro OD_REGISTRY_VALUES OD_RESTORE_REG
    DeleteRegKey /ifempty HKCU "${OD_REGKEY}"
  ${EndIf}
  StrCpy $Touched 0
  StrCpy $Published 0
  StrCpy $RegistryTouched 0
  StrCpy $BackupOwned 0
FunctionEnd

Function .onInit
  SetShellVarContext current
  SetRegView 64
  !insertmacro MUI_LANGDLL_DISPLAY
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "$(OD_REQUIRES_WINDOWS64)"
    Abort
  ${EndIf}
  Call AcquireMutex
  ReadRegStr $0 HKCU "${OD_REGKEY}" "InstallLocation"
  ${If} $0 != ""
    StrCpy $INSTDIR $0
  ${EndIf}
  StrCpy $Touched 0
  StrCpy $Published 0
  StrCpy $BackupOwned 0
  StrCpy $RegistryTouched 0
FunctionEnd

Function OnUserAbort
  ${If} $BackupOwned == 1
    Call Rollback
  ${EndIf}
FunctionEnd

Function .onInstFailed
  ${If} $BackupOwned == 1
    Call Rollback
  ${EndIf}
FunctionEnd

Function un.onInit
  SetShellVarContext current
  SetRegView 64
  ReadRegDWORD $0 HKCU "${OD_REGKEY}" "InstallerLanguage"
  ${If} $0 == 1033
  ${OrIf} $0 == 2052
  ${OrIf} $0 == 1028
  ${OrIf} $0 == 1041
    StrCpy $LANGUAGE $0
  ${EndIf}
  Call un.AcquireMutex
  StrCpy $RegistryTouched 0
  GetFullPathName $INSTDIR "$INSTDIR"
  Call un.ValidateOwnership
  IfErrors uninstall_init_failed
  ; A saved uninstaller from an older package cannot remove a newer install.
  ReadRegStr $0 HKCU "${OD_REGKEY}" "Build"
  StrCmp $0 "${OD_BUILD}" 0 uninstall_init_failed
  StrCpy $CheckPath "$INSTDIR\oddlydownloader.exe"
  Call un.CheckRegularFile
  IfErrors uninstall_init_failed
  StrCpy $CheckPath "$INSTDIR\od-cli.exe"
  Call un.CheckRegularFile
  IfErrors uninstall_init_failed
  Return
  uninstall_init_failed:
    MessageBox MB_OK|MB_ICONSTOP "$ErrorText"
    Abort
FunctionEnd

Section "$(OD_SECTION)"
  SectionIn RO
  GetFullPathName $INSTDIR "$INSTDIR"
  Call ValidateDirectory
  IfErrors install_failed
  !insertmacro OD_CHECK
  InitPluginsDir
  SetOutPath "$PLUGINSDIR\payload"
  ClearErrors
  !insertmacro OD_EXTRACT
  IfErrors install_failed
  Call SaveRegistry
  IfErrors install_failed
  ; Recheck after potentially slow extraction and before the first target write.
  Call ValidateDirectory
  IfErrors install_failed
  ClearErrors
  CreateDirectory "$INSTDIR"
  IfErrors install_failed
  StrCpy $CheckPath "$INSTDIR"
  Call CheckPath
  IfErrors install_failed
  StrCpy $BackupDir "$INSTDIR\.od-install-${OD_BUILD}"
  System::Call 'kernel32::CreateDirectoryW(w "$BackupDir", p 0) i.r0'
  ${If} $0 != 1
    Goto install_failed
  ${EndIf}
  StrCpy $BackupOwned 1
  StrCpy $ErrorText "$(OD_FAILED)"
  !insertmacro OD_PUBLISH
  StrCpy $RegistryTouched 1
  ClearErrors
  WriteRegStr HKCU "${OD_REGKEY}" "ProductId" "com.oddlydownloader.app"
  WriteRegStr HKCU "${OD_REGKEY}" "Target" "x86_64-pc-windows-msvc"
  WriteRegStr HKCU "${OD_REGKEY}" "Build" "${OD_BUILD}"
  WriteRegStr HKCU "${OD_REGKEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${OD_REGKEY}" "DisplayName" "$(OD_PRODUCT_NAME)"
  WriteRegStr HKCU "${OD_REGKEY}" "DisplayVersion" "${OD_VERSION}"
  WriteRegStr HKCU "${OD_REGKEY}" "Publisher" "OddlyDownloader Contributors"
  WriteRegStr HKCU "${OD_REGKEY}" "DisplayIcon" "$INSTDIR\oddlydownloader.exe"
  WriteRegStr HKCU "${OD_REGKEY}" "UninstallString" '$\"$INSTDIR\oddlydownloader-remove.exe$\"'
  WriteRegDWORD HKCU "${OD_REGKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${OD_REGKEY}" "NoRepair" 1
  WriteRegDWORD HKCU "${OD_REGKEY}" "EstimatedSize" ${OD_ESTIMATED_KIB}
  WriteRegDWORD HKCU "${OD_REGKEY}" "InstallerLanguage" $LANGUAGE
  IfErrors install_failed
  StrCpy $RegistryTouched 0
  StrCpy $Touched 0
  StrCpy $Published 0
  StrCpy $RollbackFailed 0
  !insertmacro OD_CLEAN_BACKUP
  !insertmacro OD_CLEAN_STAGED
  StrCpy $CheckPath "$BackupDir"
  Call CheckPath
  ${If} ${Errors}
    StrCpy $RollbackFailed 1
  ${Else}
    ClearErrors
    RMDir "$BackupDir"
    ${If} ${Errors}
      StrCpy $RollbackFailed 1
    ${EndIf}
  ${EndIf}
  StrCpy $BackupOwned 0
  ${If} $RollbackFailed == 1
    MessageBox MB_OK|MB_ICONINFORMATION "$(OD_CLEANUP_WARNING)"
  ${EndIf}
  Goto install_done
  install_failed:
    Call Rollback
    ${If} $RollbackFailed == 1
      StrCpy $ErrorText "$(OD_ROLLBACK_FAILED)"
    ${EndIf}
    MessageBox MB_OK|MB_ICONSTOP "$ErrorText"
    SetErrorLevel 1
    Abort
  install_done:
SectionEnd

Section "Uninstall"
  Call un.ValidateOwnership
  IfErrors uninstall_failed
  InitPluginsDir
  Call un.SaveRegistry
  IfErrors uninstall_failed
  System::Call 'kernel32::CopyFileW(w "$INSTDIR\${OD_MARKER}", w "$PLUGINSDIR\marker-backup.ini", i 1) i.r0'
  ${If} $0 != 1
    Goto uninstall_failed
  ${EndIf}
  !insertmacro OD_UNINSTALL
  !insertmacro OD_REMOVE_EMPTY_DIRECTORIES "un."
  ; Keep ownership and the uninstaller until all ordinary files are removed.
  StrCpy $CheckPath "$INSTDIR\${OD_MARKER}"
  Call un.CheckPath
  IfErrors uninstall_failed
  StrCpy $CheckPath "$INSTDIR\oddlydownloader-remove.exe"
  Call un.CheckPath
  IfErrors uninstall_failed
  StrCpy $RegistryTouched 1
  StrCpy $RegistryDeleteFailed 0
  !insertmacro OD_REGISTRY_VALUES OD_DELETE_REG
  ${If} $RegistryDeleteFailed == 1
    Goto uninstall_failed
  ${EndIf}
  DeleteRegKey /ifempty HKCU "${OD_REGKEY}"
  ClearErrors
  Delete "$INSTDIR\${OD_MARKER}"
  IfErrors uninstall_failed
  Delete "$INSTDIR\oddlydownloader-remove.exe"
  IfErrors uninstall_failed
  StrCpy $RegistryTouched 0
  StrCpy $CheckPath "$INSTDIR"
  Call un.CheckPath
  ${IfNot} ${Errors}
    RMDir "$INSTDIR"
  ${EndIf}
  Goto uninstall_done
  uninstall_failed:
    ${If} $RegistryTouched == 1
      StrCpy $CheckPath "$INSTDIR\${OD_MARKER}"
      Call un.CheckPath
      ${IfNot} ${Errors}
        ; Do not overwrite any file that appeared during failed cleanup.
        System::Call 'kernel32::CopyFileW(w "$PLUGINSDIR\marker-backup.ini", w "$INSTDIR\${OD_MARKER}", i 1)'
      ${EndIf}
      Call un.RestoreRegistry
    ${EndIf}
    MessageBox MB_OK|MB_ICONSTOP "$(OD_UNINSTALL_FAILED)"
    SetErrorLevel 1
    Abort
  uninstall_done:
SectionEnd
