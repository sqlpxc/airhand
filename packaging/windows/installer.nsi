Unicode true
ManifestDPIAware true
ManifestSupportedOS all
RequestExecutionLevel user
SetCompressor /SOLID lzma
SetOverwrite try
Name "Airhand"
OutFile "${OUTPUT}"
InstallDir "placeholder\Airhand"
VIProductVersion "${PRODUCT_VERSION}"
VIAddVersionKey "ProductName" "Airhand"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "Airhand Setup"
VIAddVersionKey "LegalCopyright" "Airhand contributors"

!include MUI2.nsh
!include FileFunc.nsh
!include x64.nsh
!include Win\COM.nsh
!include Win\Propkey.nsh

!define MUI_ICON "..\..\assets\icons\icon.ico"
!define MUI_UNICON "${MUI_ICON}"
!define APPID "app.airhand.desktop"

Var Mode
Var PassiveMode
Var NoShortcut
Var RequestedDir
Var ChooseScope
Var ModeAll
Var ModeUser
Var OldVersion
Var Launched
Var WelcomeText
Var ReturnToUser

!include "hooks.nsh"
!include "handoff.nsh"

LangString ScopeTitle 1033 "Installation type"
LangString ScopeTitle 2052 "安装方式"
LangString ScopeSubtitle 1033 "Who will use Airhand on this computer?"
LangString ScopeSubtitle 2052 "谁会在这台电脑上使用 Airhand？"
LangString UserOnly 1033 "For a current-user installation, run Setup as that user without administrator rights."
LangString UserOnly 2052 "仅为当前用户安装时，请以该用户的身份运行安装程序，不要以管理员身份运行。"
LangString BadInstall 1033 "Setup couldn't verify the existing installation or its location. Repair it before continuing."
LangString BadInstall 2052 "无法确认已有的安装或其位置。请先修复已有的安装。"
LangString Failed 1033 "Airhand setup failed. Check permissions, free space, config.toml and the installation details. If .airhand-unregistered exists, retry the uninstall. Keep .airhand-transaction for recovery."
LangString Failed 2052 "安装或卸载失败。请检查文件夹权限、可用空间、config.toml 和安装详情。如果有 .airhand-unregistered 文件，请重试卸载。请保留 .airhand-transaction 文件夹以便恢复。"
LangString DesktopLink 1033 "Create a desktop shortcut"
LangString DesktopLink 2052 "创建桌面快捷方式"
LangString UpgradeWelcome 2052 "直接安装即可升级，无需先卸载。$\r$\n$\r$\n安装程序会关闭 Airhand 并保留本机控制码和配对记录。正在进行的远程连接会断开。"
LangString UpgradeWelcome 1033 "Install over the existing copy. No need to uninstall first.$\r$\n$\r$\nSetup will close Airhand and keep this computer's control code and pairings. Active remote sessions will end."
LangString InstallWelcome 2052 "点击“下一步”安装 Airhand。$\r$\n$\r$\n重装时请选择与上次相同的安装方式，以沿用保留的设置。若卸载时已删除本机配置，请用新控制码重新配对。"
LangString InstallWelcome 1033 "Click Next to install Airhand.$\r$\n$\r$\nReinstalling? Choose the same installation type to reuse saved settings. If you deleted this computer's settings, pair again using its new control code."

!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipPassive
!define MUI_WELCOMEPAGE_TEXT "$WelcomeText"
!insertmacro MUI_PAGE_WELCOME
Page custom ScopePage ScopeLeave
!define MUI_PAGE_CUSTOMFUNCTION_PRE DirectoryPre
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipPassive
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION LaunchAirhand
!define MUI_FINISHPAGE_SHOWREADME
!define MUI_FINISHPAGE_SHOWREADME_TEXT "$(DesktopLink)"
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION DesktopShortcut
!define MUI_FINISHPAGE_SHOWREADME_NOTCHECKED
!insertmacro MUI_PAGE_FINISH
UninstPage custom un.RemovalPage un.RemovalPageLeave
UninstPage custom un.Components un.ComponentsLeave
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

!macro Fail CODE MESSAGE
  ${If} $PassiveMode != 1
    MessageBox MB_ICONSTOP "${MESSAGE}" /SD IDOK
  ${EndIf}
  SetErrorLevel ${CODE}
  Quit
!macroend

!macro Option NAME TARGET
  ClearErrors
  ${GetOptions} $CMDLINE "${NAME}" $0
  ${IfNot} ${Errors}
    StrCpy ${TARGET} 1
  ${EndIf}
!macroend

!macro Init
  SetRegView 64
  SetShellVarContext current
  !insertmacro Option "/P" $PassiveMode
  ${If} ${Silent}
    StrCpy $PassiveMode 1
  ${EndIf}
  ${IfNot} ${RunningX64}
  ${OrIfNot} ${AtLeastWin10}
    !insertmacro Fail 1150 "Airhand requires 64-bit Windows 10 or later."
  ${EndIf}
  UserInfo::GetAccountType
  Pop $0
  ${If} $0 == "Admin"
    StrCpy $AirhandAdmin 1
  ${EndIf}
!macroend

!macro Lock
  ; Installer and uninstaller share the lock across sessions. Windows
  ; releases the handle on process exit, including on any error path.
  System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Global\Airhand.Install") p .r0 ?e'
  Pop $1
  ${If} $0 P= 0
  ${OrIf} $1 == 183
    !insertmacro Fail 1618 "$(Failed)"
  ${EndIf}
!macroend

!macro VerifyBinding
  ReadRegStr $0 SHCTX "${AIRHAND_UNINSTKEY}" "InstallLocation"
  ReadRegStr $1 SHCTX "${AIRHAND_UNINSTKEY}" "UninstallString"
  ${If} $0 != '"$INSTDIR"'
  ${OrIf} $1 != '"$INSTDIR\uninstall.exe"'
    !insertmacro Fail 267 "$(BadInstall)"
  ${EndIf}
!macroend

; Never execute a command stored in the registry.
!macro BindRegistered
  ReadRegStr $0 SHCTX "${AIRHAND_UNINSTKEY}" "InstallLocation"
  StrCpy $INSTDIR $0 -1 1
  !insertmacro VerifyBinding
!macroend

; Called only by the unelevated parent after waiting for its own UAC child.
; Never take a launch path from the command line or the other account's HKCU.
Function FinishElevation
  ${If} $1 == ${AH_INSTALLED_RUN}
    StrCpy $OldVersion "${VERSION}"
    SetErrorLevel 0
  ${ElseIf} $1 == ${AH_RESTORED_RUN}
    SetErrorLevel 1603
  ${Else}
    SetErrorLevel $1
    Quit
  ${EndIf}
  !insertmacro Lock
  SetShellVarContext all
  !insertmacro BindRegistered
  Call AirhandCheckInstDir
  ReadRegStr $1 HKLM "${AIRHAND_UNINSTKEY}" "DisplayVersion"
  ${If} $0 != 1
  ${OrIf} $OldVersion == ""
  ${OrIf} $1 != $OldVersion
  ${OrIfNot} ${FileExists} "$INSTDIR\airhand.exe"
    !insertmacro Fail 267 "$(BadInstall)"
  ${EndIf}
  SetOutPath "$INSTDIR"
  Call LaunchAirhand
  Quit
FunctionEnd

; Never execute a program from HKCU with an administrator token. Elevate
; only for the machine scope, and bind that scope again after elevation.
Function SetMode
  ${If} $Mode == "AllUsers"
    ${If} $AirhandAdmin != 1
      ${IfNot} ${Silent}
        ${If} $AirhandExisting != ""
        ${AndIf} $PassiveMode != 1
          MessageBox MB_OKCANCEL|MB_ICONINFORMATION "$(AirhandUpgradeNeedsAdmin)" IDOK elevate
          SetErrorLevel 740
          Quit
        ${EndIf}
        elevate:
        ReadRegStr $OldVersion HKLM "${AIRHAND_UNINSTKEY}" "DisplayVersion"
        ${GetParameters} $0
        ClearErrors
        StrCpy $0 "/AllUsers /AHReturn $0"
        ; NSIS consumes the final /D= before GetParameters sees it.
        ${If} $AirhandExisting == ""
        ${AndIf} $RequestedDir != ""
          StrCpy $0 "$0 /D=$RequestedDir"
        ${EndIf}
        HideWindow
        !insertmacro WaitForSetup "runas"
        ${IfNot} ${Errors}
          Call FinishElevation
        ${EndIf}
      ${EndIf}
      !insertmacro Fail 740 "$(AirhandNoAdmin)"
    ${EndIf}
    SetShellVarContext all
    StrCpy $INSTDIR "$PROGRAMFILES64\Airhand"
  ${Else}
    ${If} $AirhandAdmin == 1
      !insertmacro Fail 5 "$(UserOnly)"
    ${EndIf}
    SetShellVarContext current
    StrCpy $INSTDIR "$LOCALAPPDATA\Programs\Airhand"
  ${EndIf}
  ${If} $AirhandExisting != ""
    !insertmacro BindRegistered
  ${ElseIf} $RequestedDir != ""
    StrCpy $INSTDIR $RequestedDir
  ${EndIf}
FunctionEnd

Function .onInit
  !insertmacro Init
  !insertmacro Option "/AHReturn" $ReturnToUser
  !insertmacro Option "/NS" $NoShortcut
  !insertmacro Option "/R" $AirhandRelaunch
  ${If} $INSTDIR != "placeholder\Airhand"
    StrCpy $RequestedDir $INSTDIR
  ${EndIf}
  ; Upgrades always win over /CurrentUser, /AllUsers and /D=.
  ReadRegStr $0 HKLM "${AIRHAND_UNINSTKEY}" "UninstallString"
  ReadRegStr $1 HKCU "${AIRHAND_UNINSTKEY}" "UninstallString"
  ${If} $0 != ""
    StrCpy $AirhandExisting "AllUsers"
  ${ElseIf} $1 != ""
    StrCpy $AirhandExisting "CurrentUser"
  ${EndIf}
  StrCpy $Mode $AirhandExisting
  StrCpy $WelcomeText "$(UpgradeWelcome)"
  ${If} $Mode == ""
    StrCpy $WelcomeText "$(InstallWelcome)"
    ClearErrors
    ${GetOptions} $CMDLINE "/AllUsers" $0
    ${IfNot} ${Errors}
      StrCpy $Mode "AllUsers"
    ${Else}
      ClearErrors
      ${GetOptions} $CMDLINE "/CurrentUser" $0
      ${IfNot} ${Errors}
        StrCpy $Mode "CurrentUser"
      ${ElseIf} $AirhandAdmin == 1
        StrCpy $Mode "AllUsers"
      ${ElseIf} $PassiveMode == 1
        StrCpy $Mode "CurrentUser"
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ${If} $Mode != ""
    Call SetMode
  ${Else}
    StrCpy $ChooseScope 1
  ${EndIf}
FunctionEnd

Function ScopePage
  ${If} $ChooseScope != 1
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "$(ScopeTitle)" "$(ScopeSubtitle)"
  nsDialogs::Create 1018
  Pop $0
  ${NSD_CreateLabel} 0 0 100% 70u "$(AirhandModeTop)"
  Pop $0
  ${NSD_CreateRadioButton} 8u 74u 95% 14u "$(AirhandModeAllUsers)"
  Pop $ModeAll
  ${NSD_CreateRadioButton} 8u 94u 95% 14u "$(AirhandModeCurrentUser)"
  Pop $ModeUser
  ; Prefer the retained scope only in the interactive picker. This hint
  ; never changes an explicit choice or authorizes reading the profile.
  SetShellVarContext all
  StrCpy $1 "$APPDATA\Airhand\host\config.toml"
  SetShellVarContext current
  ${If} $Mode == ""
  ${AndIf} ${FileExists} "$LOCALAPPDATA\Airhand\host\config.toml"
  ${AndIfNot} ${FileExists} "$1"
    StrCpy $Mode "CurrentUser"
  ${EndIf}
  ${If} $Mode == "CurrentUser"
    ${NSD_Check} $ModeUser
  ${Else}
    ${NSD_Check} $ModeAll
  ${EndIf}
  nsDialogs::Show
FunctionEnd

Function ScopeLeave
  ${NSD_GetState} $ModeAll $0
  ${If} $0 == ${BST_CHECKED}
    StrCpy $Mode "AllUsers"
  ${Else}
    StrCpy $Mode "CurrentUser"
  ${EndIf}
  Call SetMode
FunctionEnd

Function SkipPassive
  ${IfThen} $PassiveMode == 1 ${|} Abort ${|}
FunctionEnd

Function DirectoryPre
  Call SkipPassive
  ${IfThen} $AirhandExisting != "" ${|} Abort ${|}
FunctionEnd

Function LaunchAirhand
  ${If} $Launched == 1
    Return
  ${EndIf}
  StrCpy $Launched 1
  ${If} $AirhandAdmin != 1
    ExecShell "open" "$INSTDIR\airhand.exe"
  ${ElseIf} $ReturnToUser == 1
    SetErrorLevel ${AH_INSTALLED_RUN}
  ${Else}
    ; Directly elevated setup: delegate to the interactive shell if present.
    System::Call 'user32::GetShellWindow() p .r0'
    ${If} $0 P<> 0
      Exec '"$WINDIR\explorer.exe" "$INSTDIR\airhand.exe"'
    ${EndIf}
  ${EndIf}
FunctionEnd

!include "shortcuts.nsh"

Function Publish
  ReadRegStr $OldVersion SHCTX "${AIRHAND_UNINSTKEY}" "DisplayVersion"
  ClearErrors
  ${If} $AirhandExisting == ""
    WriteRegStr SHCTX "${AIRHAND_UNINSTKEY}" "DisplayName" "Airhand"
    WriteRegStr SHCTX "${AIRHAND_UNINSTKEY}" "Publisher" "airhand"
    WriteRegStr SHCTX "${AIRHAND_UNINSTKEY}" "DisplayIcon" '"$INSTDIR\airhand.exe"'
    WriteRegStr SHCTX "${AIRHAND_UNINSTKEY}" "InstallLocation" '"$INSTDIR"'
    WriteRegStr SHCTX "${AIRHAND_UNINSTKEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegDWORD SHCTX "${AIRHAND_UNINSTKEY}" "NoModify" 1
    WriteRegDWORD SHCTX "${AIRHAND_UNINSTKEY}" "NoRepair" 1
  ${EndIf}
  WriteRegStr SHCTX "${AIRHAND_UNINSTKEY}" "DisplayVersion" "${VERSION}"
FunctionEnd

Function UndoPublish
  ${If} $AirhandExisting == ""
    DeleteRegKey SHCTX "${AIRHAND_UNINSTKEY}"
    DeleteRegKey /ifempty SHCTX "${AIRHAND_USERKEY}"
  ${Else}
    WriteRegStr SHCTX "${AIRHAND_UNINSTKEY}" "DisplayVersion" "$OldVersion"
  ${EndIf}
FunctionEnd

Section "Airhand" InstallSection
  !insertmacro Lock
  ; A second setup may have completed while the wizard was open.
  ReadRegStr $0 HKLM "${AIRHAND_UNINSTKEY}" "UninstallString"
  ReadRegStr $1 HKCU "${AIRHAND_UNINSTKEY}" "UninstallString"
  ${If} $AirhandExisting != "AllUsers"
  ${AndIf} $0 != ""
    !insertmacro Fail 1618 "$(BadInstall)"
  ${EndIf}
  ${If} $AirhandExisting == ""
  ${AndIf} $1 != ""
    !insertmacro Fail 1618 "$(BadInstall)"
  ${EndIf}
  ${If} $AirhandExisting != ""
    !insertmacro VerifyBinding
  ${EndIf}
  Call AirhandCheckInstDir
  ${If} $0 != 1
    !insertmacro Fail 267 "$(AirhandDirTop)"
  ${EndIf}
  InitPluginsDir
  ClearErrors
  SetOutPath "$PLUGINSDIR"
  File "${WORK}\transaction.exe"
  SetOutPath "$PLUGINSDIR\payload"
  File /r "${WORK}\payload\*"
  WriteUninstaller "$PLUGINSDIR\payload\uninstall.exe"
  SetOutPath "$PLUGINSDIR"
  ${If} ${Errors}
    !insertmacro Fail 1603 "$(Failed)"
  ${EndIf}
  StrCpy $2 "fresh"
  ${If} $AirhandExisting != ""
    Call AirhandCheckRunning
    StrCpy $2 "upgrade"
  ${EndIf}
  ; Check that we can publish the registration before stopping the app.
  ; transaction.rs stages and checks before --stop, then registers the
  ; new payload or rolls back the files and registration on error.
  Call Publish
  ${If} ${Errors}
    Call UndoPublish
    !insertmacro Fail 1603 "$(Failed)"
  ${EndIf}
  DetailPrint "Installing Airhand ${VERSION}…"
  nsExec::ExecToLog '"$PLUGINSDIR\transaction.exe" install $Mode "$INSTDIR" $2'
  Pop $0
  ${If} $0 != 0
    Call UndoPublish
    ${If} $0 == 2
    ${AndIf} $AirhandRelaunch == 1
      ${If} $AirhandAdmin == 1
      ${AndIf} $ReturnToUser == 1
        !insertmacro Fail ${AH_RESTORED_RUN} "$(Failed)"
      ${EndIf}
      Call LaunchAirhand
    ${EndIf}
    !insertmacro Fail 1603 "$(Failed)"
  ${EndIf}
  SetOutPath "$INSTDIR"
  WriteRegStr SHCTX "${AIRHAND_UNINSTKEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  SectionGetSize ${InstallSection} $0
  WriteRegDWORD SHCTX "${AIRHAND_UNINSTKEY}" "EstimatedSize" $0
  ${If} $AirhandExisting == ""
    DeleteRegValue SHCTX "${AIRHAND_STARTUPKEY}" "Airhand"
    ${If} $NoShortcut != 1
      !insertmacro Shortcut "$SMPROGRAMS\Airhand.lnk"
      ${IfThen} $PassiveMode == 1 ${|} Call DesktopShortcut ${|}
    ${EndIf}
  ${EndIf}
  ${IfThen} $AirhandRelaunch == 1 ${|} Call LaunchAirhand ${|}
  ${IfThen} $PassiveMode == 1 ${|} SetAutoClose true ${|}
SectionEnd

Function un.onInit
  !insertmacro Init
  StrCpy $ComponentMask 0
  ; Bind to this uninstaller, not whichever copy is the preferred host.
  ReadRegStr $0 HKLM "${AIRHAND_UNINSTKEY}" "InstallLocation"
  ReadRegStr $1 HKCU "${AIRHAND_UNINSTKEY}" "InstallLocation"
  ${If} $0 == '"$INSTDIR"'
    StrCpy $Mode "AllUsers"
    SetShellVarContext all
    ${If} $AirhandAdmin != 1
      ${If} $PassiveMode != 1
        ClearErrors
        ExecShell "runas" "$INSTDIR\uninstall.exe"
        ${IfNot} ${Errors}
          Quit
        ${EndIf}
      ${EndIf}
      !insertmacro Fail 740 "$(AirhandUninstallNeedsAdmin)"
    ${EndIf}
  ${ElseIf} $1 == '"$INSTDIR"'
    ${If} $AirhandAdmin == 1
      !insertmacro Fail 5 "$(UserOnly)"
    ${EndIf}
    StrCpy $Mode "CurrentUser"
  ${Else}
    !insertmacro Fail 267 "$(BadInstall)"
  ${EndIf}
FunctionEnd

Section Uninstall
  !insertmacro Lock
  !insertmacro VerifyBinding
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File "${WORK}\transaction.exe"
  StrCpy $2 "uninstall"
  ${If} $PassiveMode != 1
  ${AndIf} $KeepHost == ""
    !insertmacro Fail 1603 "$(Failed)"
  ${ElseIf} $KeepHost == "resume"
    StrCpy $2 "resume"
  ${ElseIf} $KeepHost == ${BST_CHECKED}
    StrCpy $2 "keep"
  ${EndIf}
  ; --uninstall is scoped by the host to its own executable. Do not fall
  ; back to deleting an arbitrary service by name if that check fails.
  nsExec::ExecToLog '"$PLUGINSDIR\transaction.exe" remove $Mode "$INSTDIR" $2 $ComponentMask'
  Pop $0
  ${If} $0 != 0
    !insertmacro Fail 1603 "$(Failed)"
  ${EndIf}
  !insertmacro RemoveShortcut "$SMPROGRAMS\Airhand.lnk"
  !insertmacro RemoveShortcut "$DESKTOP\Airhand.lnk"
  DeleteRegValue SHCTX "${AIRHAND_STARTUPKEY}" "Airhand"
  ${If} $Mode == "AllUsers"
    ReadRegStr $0 HKLM "${AIRHAND_VDDKEY}" "Instance"
    ${If} $0 == ""
      DeleteRegValue HKLM "${AIRHAND_VDDKEY}" "Asked"
      DeleteRegKey /ifempty HKLM "${AIRHAND_VDDKEY}"
    ${EndIf}
  ${EndIf}
  DeleteRegKey /ifempty SHCTX "${AIRHAND_USERKEY}"
  ; --uninstall removes the service's own LAN rule, not the user's rules.
  DeleteRegKey SHCTX "${AIRHAND_UNINSTKEY}"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  ${IfThen} $PassiveMode == 1 ${|} SetAutoClose true ${|}
SectionEnd
