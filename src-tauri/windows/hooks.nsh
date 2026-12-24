; Ganchos del instalador NSIS de Tauri (bundle.windows.nsis.installerHooks).
;
; musicrg_tap.dll es la DLL de "Taskbar background": la carga Explorer, no
; MusicRG, así que al actualizar sigue cargada (y bloqueada) aunque MusicRG
; ya esté cerrado. Un archivo bloqueado no se puede sobrescribir, pero sí
; renombrar: se aparta con un nombre único y se copia la nueva. Explorer
; sigue con la vieja hasta que se reinicia; MusicRG carga la nueva por su
; ruta, que es otra.

; La app se llama "RG Tools" para el usuario, pero PRODUCTNAME sigue siendo
; MusicRG: de él salen la carpeta de instalación y las claves del registro, y
; cambiarlo haría que una actualización instalara otra app al lado. Por eso
; aquí se cambian solo los nombres que se ven.

; El acceso directo de MusicRG en `dir` (si es nuestro) pasa a "RG Tools".
!macro RG_RENAME_SHORTCUT dir
  !insertmacro IsShortcutTarget "${dir}\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  Pop $0
  ${If} $0 = 1
    ${If} ${FileExists} "${dir}\RG Tools.lnk"
      Delete "${dir}\${PRODUCTNAME}.lnk"
    ${Else}
      Rename "${dir}\${PRODUCTNAME}.lnk" "${dir}\RG Tools.lnk"
    ${EndIf}
  ${EndIf}
!macroend

!macro RG_DELETE_SHORTCUT dir
  !insertmacro IsShortcutTarget "${dir}\RG Tools.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  Pop $0
  ${If} $0 = 1
    !insertmacro UnpinShortcut "${dir}\RG Tools.lnk"
    Delete "${dir}\RG Tools.lnk"
  ${EndIf}
!macroend

; Lo que se lee en el instalador.
Caption "RG Tools Setup"
!define MUI_WELCOMEPAGE_TITLE "Welcome to RG Tools Setup"
!define MUI_WELCOMEPAGE_TEXT "Setup will guide you through the installation of RG Tools.$\r$\n$\r$\nClick Next to continue."
!define MUI_FINISHPAGE_TITLE "Completing RG Tools Setup"
!define MUI_FINISHPAGE_TEXT "RG Tools has been installed on your computer.$\r$\n$\r$\nClick Finish to close Setup."

; La casilla "crear acceso directo" de la última página se ejecuta después de
; NSIS_HOOK_POSTINSTALL: su acceso directo se renombra al cerrar el instalador.
; Aquí aún no existen PRODUCTNAME ni las macros de la plantilla.
Function .onGUIEnd
  ${If} ${FileExists} "$INSTDIR\musicrg.exe"
  ${AndIf} ${FileExists} "$DESKTOP\MusicRG.lnk"
    Delete "$DESKTOP\RG Tools.lnk"
    Rename "$DESKTOP\MusicRG.lnk" "$DESKTOP\RG Tools.lnk"
  ${EndIf}
FunctionEnd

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
  ; El nombre en "Aplicaciones instaladas", el menú Inicio y el escritorio.
  WriteRegStr SHCTX "${UNINSTKEY}" "DisplayName" "RG Tools"
  !insertmacro RG_RENAME_SHORTCUT "$SMPROGRAMS"
  !insertmacro RG_RENAME_SHORTCUT "$DESKTOP"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; Al actualizar también se pasa por aquí: los accesos directos se quedan.
  ${If} $UpdateMode <> 1
    !insertmacro RG_DELETE_SHORTCUT "$SMPROGRAMS"
    !insertmacro RG_DELETE_SHORTCUT "$DESKTOP"
  ${EndIf}
  Delete "$INSTDIR\musicrg_tap.dll.*.old"
  Delete "$INSTDIR\musicrg_tap-*.dll"
  RMDir "$INSTDIR"
!macroend
