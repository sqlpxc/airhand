; Only a completed install or rollback may request a tray launch over UAC.
!define AH_INSTALLED_RUN 18242
!define AH_RESTORED_RUN 18243

; ExecShellWait only waits. We also need the child's exit code.
; Input: $0 = arguments for this same executable. Output: $1 = exit code,
; error flag set on launch/wait failure. Scratch registers: $2 .. $9.
!macro WaitForSetup VERB
  !if ${NSIS_PTR_SIZE} != 4
    !error "The setup handoff requires the stock Win32 NSIS stub"
  !endif
  StrCpy $1 740
  StrCpy $2 "$EXEPATH"
  System::Call '*(&w${NSIS_MAX_STRLEN} r0) p .r3'
  System::Call '*(&w${NSIS_MAX_STRLEN} r2) p .r4'
  System::Call '*(&w16 "${VERB}") p .r5'
  ; SHELLEXECUTEINFOW: NOCLOSEPROCESS | NOASYNC | FLAG_NO_UI.
  System::Call '*(i 60, i 0x540, p $HWNDPARENT, p r5, p r4, p r3, p 0, i 1, p 0, p 0, p 0, p 0, i 0, p 0, p 0) p .r6'
  System::Call 'shell32::ShellExecuteExW(p r6) i .r7 ?e'
  Pop $9
  System::Call '*$6(i,i,p,p,p,p,p,i,p,p,p,p,i,p,p .r8)'
  System::Free $6
  System::Free $5
  System::Free $4
  System::Free $3
  ${If} $7 <> 0
  ${AndIf} $8 P<> 0
    System::Call 'kernel32::WaitForSingleObject(p r8, i -1) i .r9'
    StrCpy $7 0
    ${If} $9 == 0
      System::Call 'kernel32::GetExitCodeProcess(p r8, *i .r1) i .r7'
    ${EndIf}
    System::Call 'kernel32::CloseHandle(p r8)'
  ${Else}
    StrCpy $7 0
  ${EndIf}
  ClearErrors
  ${IfThen} $7 == 0 ${|} SetErrors ${|}
!macroend
