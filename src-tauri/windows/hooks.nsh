; Ganchos del instalador NSIS de Tauri (bundle.windows.nsis.installerHooks).
;
; musicrg_tap.dll es la DLL de "Taskbar background": la carga Explorer, no
; MusicRG, así que al actualizar sigue cargada (y bloqueada) aunque MusicRG
; ya esté cerrado. Un archivo bloqueado no se puede sobrescribir, pero sí
; renombrar: se aparta con un nombre único y se copia la nueva. Explorer
; sigue con la vieja hasta que se reinicia; MusicRG carga la nueva por su
; ruta, que es otra.

!macro NSIS_HOOK_PREINSTALL
  ; Restos de actualizaciones anteriores que Explorer ya soltó. Las que
  ; sigan cargadas no se pueden borrar y se quedan para la próxima vez.
  Delete "$INSTDIR\musicrg_tap.dll.*.old"
  ${If} ${FileExists} "$INSTDIR\musicrg_tap.dll"
    Push $0
    System::Call "kernel32::GetTickCount() i .r0"
    Rename "$INSTDIR\musicrg_tap.dll" "$INSTDIR\musicrg_tap.dll.$0.old"
    Pop $0
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Hasta la 3.1.0 la DLL iba dentro de musicrg.exe y la app la escribía
  ; aquí como musicrg_tap-<huella>.dll. Ya no se usan.
  Delete "$INSTDIR\musicrg_tap-*.dll"
  Delete "$INSTDIR\musicrg_tap-*.tmp"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  Delete "$INSTDIR\musicrg_tap.dll.*.old"
  Delete "$INSTDIR\musicrg_tap-*.dll"
  RMDir "$INSTDIR"
!macroend
