; 安装/升级前先停掉桌面壳和它拉起的内置 tc。
; 否则旧 tc.exe 会锁住文件，NSIS 无法覆盖 bin\tc.exe，升级后仍跑旧内核。
!macro NSIS_HOOK_PREINSTALL
  nsExec::Exec 'taskkill /F /IM tongchuan-desktop.exe /T'
  nsExec::Exec 'taskkill /F /IM tc.exe /T'
  Sleep 800
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec 'taskkill /F /IM tongchuan-desktop.exe /T'
  nsExec::Exec 'taskkill /F /IM tc.exe /T'
  Sleep 800
  ; 卸载必须清右键菜单：不删的话「用通传发送到 …」残留指向已删除的 exe，
  ; 用户点了报错，之后装到别的路径也会被旧项干扰。升级不必删（壳启动会重建）。
  StrCpy $0 0
  Loop_:
    StrCmp $0 4 Loop_End
    DeleteRegKey HKCU "Software\Classes\*\shell\TongchuanMenu_$0"
    DeleteRegKey HKCU "Software\Classes\Directory\shell\TongchuanMenu_$0"
    DeleteRegKey HKCU "Software\Classes\Folder\shell\TongchuanMenu_$0"
    IntOp $0 $0 + 1
    Goto Loop_
  Loop_End:
!macroend
