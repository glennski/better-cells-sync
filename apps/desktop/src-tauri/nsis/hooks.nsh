; Installer hooks. The installer is per user, so $INSTDIR is in the profile.

; Asks a running application to quit and waits up to 30 s until its program file is free.
; Whatever still runs after that is closed by the template.
!macro BetterCellsQuit
  Push $R0
  Push $R1
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    ; Starts nothing if the application is not running.
    Exec '"$INSTDIR\${MAINBINARYNAME}.exe" --quit'
    StrCpy $R0 0
    ${Do}
      Sleep 500
      IntOp $R0 $R0 + 1
      ; A program file cannot be opened for writing while it runs.
      ClearErrors
      FileOpen $R1 "$INSTDIR\${MAINBINARYNAME}.exe" a
      ${IfNot} ${Errors}
        FileClose $R1
        ${ExitDo}
      ${EndIf}
    ${LoopUntil} $R0 >= 60
  ${EndIf}
  ClearErrors
  Pop $R1
  Pop $R0
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro BetterCellsQuit
!macroend

; An update runs none of this: the sync root, autostart and all data stay.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    !insertmacro BetterCellsQuit
    ; Saves files that were never uploaded, then removes the sync root from Windows.
    ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --unregister'
    ClearErrors
  ${EndIf}
!macroend
